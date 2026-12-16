mod launch;
pub(super) mod manual;
pub(super) mod tools;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Model, Permission, Status, workspace::Workspace};
use crate::Agent;

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Access {
    Review,
    Edit,
}

impl Access {
    fn inherited(&self, parent: &Status, child: Agent) -> Result<Option<Permission>> {
        use Permission::*;

        let mode = parent.permissions.as_ref().map(|p| p.current);
        if parent.agent == Agent::Pi.id() {
            ensure!(mode.is_none(), "Unexpected Pi permissions");
        } else {
            let agent = Agent::LOCAL
                .iter()
                .find(|a| a.id() == parent.agent)
                .context("Unknown parent agent")?;
            ensure!(
                mode.is_some_and(|m| m != Native && Permission::choices(*agent).contains(&m)),
                "Unverified parent permissions"
            );
        }
        ensure!(
            mode != Some(DontAsk) || (child == Agent::Claude && *self == Self::Edit),
            "Cannot combine Don't ask with this child mode"
        );
        if *self == Self::Review {
            return Ok(match child {
                Agent::Pi => None,
                Agent::Codex => Some(ReadOnly),
                Agent::Claude | Agent::Antigravity => Some(Plan),
            });
        }
        ensure!(
            !mode.is_some_and(Permission::blocks_task_edits),
            "Editing unavailable"
        );

        // Automatic approvals have different meanings across agents. Transfer
        // them only within one adapter. Bypass always ends at the parent.
        if parent.agent == child.id() && mode != Some(Bypass) {
            return Ok(mode);
        }
        Ok(manual_mode(child))
    }
}

fn manual_mode(agent: Agent) -> Option<Permission> {
    match agent {
        Agent::Pi => None,
        Agent::Codex => Some(Permission::Workspace),
        Agent::Claude | Agent::Antigravity => Some(Permission::Default),
    }
}

enum Outcome<'a> {
    Answer(&'a str),
    Cancelled,
    Failed,
}

const COMPLETE: &str = "MAESTRO_COMPLETE";
const INCOMPLETE: &str = "MAESTRO_INCOMPLETE";

// A successful native turn can still be a refusal. Do not infer the result
// from free-form prose, or treat a missing report as success.
fn report(answer: &str) -> (bool, &str) {
    let answer = answer.trim();
    let Some((status, body)) = answer.split_once('\n') else {
        return (false, answer);
    };
    let body = body.trim();
    match status.trim_end() {
        COMPLETE if !body.is_empty() => (true, body),
        INCOMPLETE => (false, body),
        _ => (false, answer),
    }
}

struct Attempt {
    id: String,
    worker: String,
    agent: Agent,
    model: Model,
    access: Access,
    permission: Option<Permission>,
    workspace: Workspace,
}

// Only use a fresh, authenticated local status. Activity changes during a task;
// a change to the conversation, profile, model or access requires revalidation.
fn identity(status: &Status) -> Result<String> {
    ensure!(
        status.state != "disconnected" && status.model.is_some(),
        "Unverified task participant"
    );
    Ok(serde_json::to_string(&Status {
        state: String::new(),
        ..status.clone()
    })?)
}

// A subreaper can adopt a worker on Linux. It is not the launcher and
// cannot claim results or submit another prompt.
pub(super) fn owner() -> Option<u32> {
    let original = std::env::var("MAESTRO_TASK_OWNER").ok()?.parse().ok()?;
    let current = nix::unistd::getppid().as_raw();
    (current > 1 && current as u32 == original).then_some(original)
}

pub(super) fn orphan(worker: &str) -> Result<()> {
    crate::storage::state()?.execute(
        "UPDATE attempts SET phase = 'orphaned'
         WHERE child_worker = ? AND phase IN ('reserved', 'running', 'unconfirmed')",
        [worker],
    )?;
    Ok(())
}

pub(super) fn finish_orphan(agent: Agent, worker: &str, id: &str) -> Result<()> {
    // The launcher may have exited during our final wait, after the last poll.
    orphan(worker)?;
    // An editing copy may contain the only surviving version of a change.
    let saved: Option<String> = crate::storage::state()?
        .query_row(
            "SELECT child FROM attempts WHERE child_worker = ? AND phase = 'orphaned'
         AND editing = 0 AND child IS NOT NULL",
            [worker],
            |r| r.get(0),
        )
        .optional()?;
    let Some(saved) = saved else { return Ok(()) };
    let child: Status = serde_json::from_str(&saved)?;
    let current = super::status(agent, worker, id, "managed", None)?;
    ensure!(
        child.same_target(&super::local::session(agent, current)),
        "Orphan identity changed"
    );
    Workspace::remove_orphan(Path::new(&child.cwd), &std::fs::File::open(".")?)
}

pub(super) fn label_orphans(sessions: &mut [crate::Session]) -> Result<()> {
    let db = crate::storage::state()?;
    if db.table_exists(None, "attempts")? {
        let mut query = db.prepare(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE child_worker = ? AND phase = 'orphaned')",
        )?;
        for s in sessions {
            if let Some(id) = s.location.strip_prefix("worker:")
                && query.query_row([id], |r| r.get::<_, bool>(0))?
            {
                s.group = format!("Parent exited · {}", &id[..8]);
            }
        }
    }
    Ok(())
}

// Read the active and pending sets in one snapshot. A child can finish
// between opening the confirmation and the worker receiving the decision.
pub(crate) fn end_results(worker: &str) -> Result<Option<Vec<String>>> {
    let db = crate::storage::state()?;
    let mut pending = Vec::new();
    if db.table_exists(None, "attempts")? {
        let mut query = db.prepare(
            "SELECT phase, attempt FROM attempts WHERE parent_worker = ?
             AND phase IN ('reserved', 'running', 'pending') ORDER BY attempt",
        )?;
        let mut rows = query.query([worker])?;
        while let Some(row) = rows.next()? {
            if row.get_ref(0)?.as_str()? != "pending" {
                return Ok(None);
            }
            pending.push(row.get(1)?);
        }
    }
    Ok(Some(pending))
}

impl Attempt {
    // The request ID is stable across redelivery. Reserve the worker before
    // spawning it, so a crash cannot turn a repeated request into a second launch.
    fn begin(
        db: &Connection,
        parent: &Status,
        request: Uuid,
        agent: Agent,
        model: &Model,
        access: Access,
        authorized_files: &[&str],
    ) -> Result<Self> {
        let permission = access.inherited(parent, agent)?;
        ensure!(
            db.is_autocommit(),
            "Task reservation must commit before launch"
        );
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS attempts (
                attempt TEXT PRIMARY KEY, task TEXT NOT NULL,
                parent_worker TEXT NOT NULL, parent TEXT NOT NULL,
                child_worker TEXT NOT NULL UNIQUE, child TEXT,
                editing INTEGER NOT NULL, phase TEXT NOT NULL, submitted INTEGER NOT NULL DEFAULT 0,
                outcome TEXT, result TEXT,
                UNIQUE (parent_worker, task)
            )",
        )?;
        let id = Uuid::new_v4().to_string();
        let worker = Uuid::new_v4().to_string();
        let inserted = db.execute(
            "INSERT INTO attempts(attempt, task, parent_worker, parent, child_worker, editing, phase)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, 'reserved'
             WHERE NOT EXISTS (SELECT 1 FROM attempts WHERE child_worker = ?3)
             ON CONFLICT(parent_worker, task) DO NOTHING",
            params![
                id,
                request.to_string(),
                parent.worker,
                identity(parent)?,
                worker,
                access == Access::Edit
            ],
        )?;
        ensure!(inserted == 1, "Duplicate or nested task");
        let workspace = match Workspace::prepare(Path::new(&parent.cwd), authorized_files) {
            Ok(workspace) => workspace,
            Err(error) => {
                startup_failed(db, &id, agent)?;
                return Err(error);
            }
        };
        Ok(Self {
            id,
            worker,
            agent,
            model: model.clone(),
            access,
            permission,
            workspace,
        })
    }

    // Start with the child's own configuration. Only request a change that
    // narrows it, then require a fresh native report before binding.
    fn restriction(&self, child: &Status) -> Result<Option<Permission>> {
        use Permission::*;

        ensure!(
            child.state == "idle"
                && child.worker == self.worker
                && child.agent == self.agent.id()
                && child.model.as_ref().is_some_and(|m| self.model.accepts(m))
                && Path::new(&child.cwd) == self.workspace.path(),
            "Unexpected child"
        );
        let Some(limit) = self.permission else {
            ensure!(child.permissions.is_none(), "Unexpected Pi permissions");
            return Ok(None);
        };
        let modes = child
            .permissions
            .as_ref()
            .context("Missing child permissions")?;
        let current = modes.current;
        ensure!(
            Permission::choices(self.agent).contains(&current)
                && !matches!(current, Native | Bypass),
            "Unverified child permissions"
        );
        if current == limit {
            return Ok(None);
        }
        let required = match (current, limit) {
            (Plan | ReadOnly, _) => anyhow::bail!("Child does not permit editing"),
            (DontAsk, Plan) => anyhow::bail!("Cannot combine Don't ask and Plan"),
            (DontAsk, _) | (Default | Workspace, Auto | AcceptEdits) => return Ok(None),
            (_, Plan | ReadOnly | DontAsk | Default | Workspace) => limit,
            // Neither automatic policy is a safe substitute for the other.
            (Auto | AcceptEdits, Auto | AcceptEdits) => Default,
            _ => anyhow::bail!("Incompatible child permissions"),
        };
        ensure!(
            modes.choices.contains(&required),
            "Required child mode unavailable"
        );
        Ok(Some(required))
    }

    fn bind(&self, db: &Connection, child: &Status) -> Result<()> {
        ensure!(
            self.restriction(child)?.is_none(),
            "Child permissions not confirmed"
        );
        let updated = db.execute(
            "UPDATE attempts SET child = ?1, phase = 'running'
             WHERE attempt = ?2 AND child_worker = ?3 AND phase = 'reserved'",
            params![identity(child)?, self.id, child.worker],
        )?;
        ensure!(updated == 1, "Attempt already bound");
        Ok(())
    }

    // Claim before sending. A broken connection can leave delivery uncertain
    // even when the child already received the prompt.
    fn claim_prompt(&self, db: &Connection, child: &Status) -> Result<()> {
        ensure!(
            db.is_autocommit(),
            "Task claim must commit before submission"
        );
        let updated = db.execute(
            "UPDATE attempts SET submitted = 1
             WHERE attempt = ? AND child = ? AND phase = 'running' AND submitted = 0",
            params![self.id, identity(child)?],
        )?;
        ensure!(updated == 1, "Stale or repeated task submission");
        Ok(())
    }

    fn finish(&self, db: &Connection, child: &Status, outcome: Outcome) -> Result<()> {
        let mut result = json!({
            "child": {"agent":child.agent,"conversation":child.id,"model":child.model},
            "attempt":self.id,
        });
        match outcome {
            Outcome::Answer(answer) => {
                let proposals = self.workspace.proposals()?;
                ensure!(
                    self.access == Access::Edit || proposals.is_empty(),
                    "Review modified files"
                );
                let (complete, finding) = report(answer);
                result["finding"] = json!(
                    self.workspace
                        .project_references(&crate::plain_lines(finding))
                );
                if complete {
                    result["outcome"] = json!("completed");
                    result["proposals"] = json!(proposals);
                } else {
                    result["outcome"] = json!("incomplete");
                }
            }
            Outcome::Cancelled => result["outcome"] = json!("cancelled"),
            Outcome::Failed => result["outcome"] = json!("failed"),
        }
        let updated = db.execute(
            "UPDATE attempts SET result = ?1, phase = 'pending', outcome = ?4
             WHERE attempt = ?2 AND child = ?3 AND phase = 'running'",
            params![
                result.to_string(),
                self.id,
                identity(child)?,
                result["outcome"].as_str()
            ],
        )?;
        ensure!(updated == 1, "Stale child result");
        Ok(())
    }
}

// Use only when no process started or the owning launcher confirmed its exit.
// A timeout alone cannot establish that the worker stopped.
fn startup_failed(db: &Connection, attempt: &str, agent: Agent) -> Result<()> {
    let failure =
        json!({"attempt":attempt,"agent":agent.id(),"outcome":"failed","stage":"startup"});
    let updated = db.execute(
        "UPDATE attempts SET result = ?1, phase = 'pending'
         WHERE attempt = ?2 AND phase = 'reserved'",
        params![failure.to_string(), attempt],
    )?;
    ensure!(updated == 1, "Attempt no longer awaiting launch");
    Ok(())
}

fn collect(db: &Connection, parent: &Status, task: Uuid) -> Result<Value> {
    // Commit before writing to the parent. A lost connection after this point
    // is an uncertain delivery, not permission to send another copy.
    let tx = db.unchecked_transaction()?;
    let result: String = tx.query_row(
        "UPDATE attempts SET phase = 'sending'
         WHERE task = ?1 AND parent_worker = ?2 AND parent = ?3 AND phase = 'pending'
         RETURNING result",
        params![task.to_string(), parent.worker, identity(parent)?],
        |row| row.get(0),
    )?;
    let mut result: Value = serde_json::from_str(&result)?;
    result["request_id"] = json!(task.to_string());
    tx.commit()?;
    Ok(result)
}

// Only a native collect result can clear a claim. Compare the entire original
// payload, including any proposed changes, in the same write as the transition.
pub(super) fn acknowledge(
    db: &Connection,
    parent: &str,
    request: &str,
    mut result: Value,
) -> Result<()> {
    ensure!(result["request_id"] == request, "Wrong request");
    result.as_object_mut().unwrap().remove("request_id");
    let attempt = result["attempt"].as_str().context("Missing attempt")?;
    let updated = db.execute(
        "UPDATE attempts SET phase = 'delivered', result = NULL
         WHERE parent = ? AND task = ? AND attempt = ? AND phase = 'sending' AND result = ?",
        params![parent, request, attempt, result.to_string()],
    )?;
    ensure!(updated == 1, "No matching delivery");
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::managed::Permissions;
    use std::{fs, path::Path};

    fn worker(agent: Agent, cwd: &Path) -> Status {
        Status {
            agent: agent.id().into(),
            worker: Uuid::new_v4().to_string(),
            id: Uuid::new_v4().to_string(),
            state: "idle".into(),
            model: Some(Model {
                provider: "isolated".into(),
                id: "offline".into(),
                effort: None,
            }),
            permissions: match agent {
                Agent::Pi => None,
                Agent::Codex => Some(Permissions::live(agent, Permission::Workspace)),
                _ => Some(Permissions::live(agent, Permission::Default)),
            },
            pid: std::process::id(),
            cwd: cwd.to_str().unwrap().into(),
            profile: [None, None, None],
        }
    }

    pub(in crate::managed) struct Claim {
        pub result: Value,
        db: Connection,
        _root: tempfile::TempDir,
    }

    impl Claim {
        pub fn new(agent: Agent, live: &crate::managed::live::Broadcast) -> Result<Self> {
            let root = tempfile::tempdir()?;
            let path = root.path().join("tasks.sqlite3");
            let db = Connection::open(&path)?;
            let parent = worker(agent, root.path());
            let request = Uuid::new_v4();
            let attempt = Attempt::begin(
                &db,
                &parent,
                request,
                agent,
                parent.model.as_ref().unwrap(),
                Access::Edit,
                &["example"],
            )?;
            let mut child = worker(agent, attempt.workspace.path());
            child.worker = attempt.worker.clone();
            attempt.bind(&db, &child)?;
            attempt.claim_prompt(&db, &child)?;
            fs::write(attempt.workspace.path().join("example"), "proposal\n")?;
            let answer = format!(
                "MAESTRO_COMPLETE\n[Created](file://{}/example#L1)",
                child.cwd
            );
            attempt.finish(&db, &child, Outcome::Answer(&answer))?;
            let result = collect(&db, &parent, request)?;
            assert_eq!(result["finding"], "[Created](./example#L1)");
            assert_eq!(result["proposals"][0]["kind"], "Create");
            live.expect_receipt(
                live.active_turn(),
                request.to_string(),
                identity(&parent)?,
                Connection::open(path)?,
            )?;
            Ok(Self {
                result,
                db,
                _root: root,
            })
        }

        pub fn delivered(&self) -> bool {
            let (phase, cleared): (String, bool) = self
                .db
                .query_row("SELECT phase, result IS NULL FROM attempts", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(cleared, phase == "delivered");
            cleared
        }
    }

    #[test]
    fn completion_requires_an_explicit_report_and_a_public_summary() {
        assert_eq!(
            report("MAESTRO_COMPLETE\r\nNo defects found."),
            (true, "No defects found.")
        );
        assert_eq!(
            report("MAESTRO_INCOMPLETE\nAccess denied."),
            (false, "Access denied.")
        );
        for text in [
            "MAESTRO_COMPLETE",
            "MAESTRO_COMPLETE\n  ",
            "Quote:\nMAESTRO_COMPLETE\nok",
        ] {
            assert!(!report(text).0);
        }
    }

    #[test]
    fn inline_workers_follow_the_bound_chat_and_not_an_idle_or_reused_process() -> Result<()> {
        use crate::Session;
        use crate::managed::workers::{Activity, for_chat};

        let root = tempfile::tempdir()?;
        let path = root.path().join("tasks.sqlite3");
        let db = Connection::open(&path)?;
        let mut parent = worker(Agent::Pi, root.path());
        parent.profile = crate::managed::profile(Agent::Pi);
        let session = |s: &Status, agent| Session {
            location: format!("worker:{}", s.worker),
            managed_pid: Some(s.pid),
            model: s.model.clone(),
            permissions: s.permissions.clone(),
            agent,
            group: String::new(),
            cwd: s.cwd.clone(),
            state: s.state.clone(),
            host_id: Some("local".into()),
            conversation_id: Some(s.id.clone()),
        };
        let mut chat = session(&parent, Agent::Pi);
        assert!(for_chat(&db, &chat, &[])?.is_empty());
        let request = Uuid::new_v4();
        let attempt = Attempt::begin(
            &db,
            &parent,
            request,
            Agent::Codex,
            parent.model.as_ref().unwrap(),
            Access::Edit,
            &[],
        )?;
        let mut child = worker(Agent::Codex, attempt.workspace.path());
        child.profile = crate::managed::profile(Agent::Codex);
        child.worker = attempt.worker.clone();
        let mut live = [session(&child, Agent::Codex)];
        assert!(for_chat(&db, &chat, &live)?.is_empty());
        attempt.bind(&db, &child)?;
        let mut wrong = chat.clone();
        wrong.conversation_id = Some(Uuid::new_v4().to_string());
        assert!(for_chat(&db, &wrong, &live)?.is_empty());
        chat.model = None;
        assert_eq!(for_chat(&db, &chat, &live)?[0].activity, Activity::Waiting);
        live[0].state = "blocked".into();
        assert_eq!(for_chat(&db, &chat, &live)?[0].activity, Activity::Blocked);
        live[0].managed_pid = Some(child.pid + 1);
        assert_eq!(
            for_chat(&db, &chat, &live)?[0].activity,
            Activity::Disconnected
        );
        let refusal = "I can’t review test_shipping.py. No reading tool is available.";
        attempt.finish(&db, &child, Outcome::Answer(refusal))?;
        drop(db);
        let db = Connection::open(&path)?;
        assert_eq!(for_chat(&db, &chat, &[])?[0].activity, Activity::Pending);
        let result = collect(&db, &parent, request)?;
        assert_eq!(result["outcome"], "incomplete");
        assert_eq!(result["finding"], refusal);
        assert!(result.get("proposals").is_none());
        assert_eq!(
            for_chat(&db, &chat, &[])?[0].activity,
            Activity::Unconfirmed
        );
        acknowledge(&db, &identity(&parent)?, &request.to_string(), result)?;
        assert_eq!(for_chat(&db, &chat, &[])?[0].activity, Activity::Incomplete);
        Ok(())
    }

    #[test]
    fn only_the_original_parent_can_collect_once_after_reopening() -> Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        fs::create_dir(&project)?;
        let file = project.join("example");
        let path = root.path().join("state.sqlite3");
        for agent in Agent::LOCAL {
            fs::write(&file, "pending\n")?;
            let mut parent = worker(agent, &project);
            let request = Uuid::new_v4();
            let open = |db: &Connection, parent: &Status| {
                Attempt::begin(
                    db,
                    parent,
                    request,
                    agent,
                    parent.model.as_ref().unwrap(),
                    Access::Edit,
                    &["example"],
                )
            };
            let db = Connection::open(&path)?;
            let attempt = open(&db, &parent)?;
            let other = Connection::open(&path)?;
            assert!(open(&other, &parent).is_err());
            let mut child = worker(agent, attempt.workspace.path());
            assert!(attempt.bind(&db, &child).is_err());
            child.worker = attempt.worker.clone();
            attempt.bind(&db, &child)?;
            assert!(attempt.bind(&other, &child).is_err());
            attempt.claim_prompt(&db, &child)?;
            assert!(
                attempt
                    .claim_prompt(&Connection::open(&path)?, &child)
                    .is_err()
            );
            assert!(open(&other, &child).is_err());
            let id = child.id.clone();
            child.id = Uuid::new_v4().to_string();
            assert!(attempt.finish(&db, &child, Outcome::Failed).is_err());
            child.id = id;
            fs::write(attempt.workspace.path().join("example"), "proposal\n")?;
            fs::write(&file, "parent changed\n")?;
            let answer = format!(
                "MAESTRO_COMPLETE\nSee [example](file://{0}/example#L7) and `{0}/example:7`.",
                child.cwd
            );
            attempt.finish(&db, &child, Outcome::Answer(&answer))?;
            assert!(attempt.finish(&other, &child, Outcome::Failed).is_err());
            let key = attempt.id.clone();
            drop((db, other, attempt));
            let db = Connection::open(&path)?;
            let original = parent.id.clone();
            parent.id = Uuid::new_v4().to_string();
            assert!(collect(&db, &parent, request).is_err());
            parent.id = original;
            parent.profile[0] = Some("different-home".into());
            assert!(collect(&db, &parent, request).is_err());
            parent.profile[0] = None;
            let result = collect(&db, &parent, request)?;
            assert_eq!(result["child"]["conversation"], child.id);
            assert_eq!(result["request_id"], request.to_string());
            assert_eq!(result["attempt"], key);
            assert!(result.get("next").is_none());
            assert_eq!(result["outcome"], "completed");
            assert_eq!(
                result["finding"],
                "See [example](./example#L7) and `./example:7`."
            );
            assert_eq!(result["proposals"][0]["conflict"], true);
            assert!(
                result["proposals"][0]["change"]["patch"]
                    .as_str()
                    .unwrap()
                    .contains("-pending\n+proposal")
            );
            assert_eq!(fs::read_to_string(&file)?, "parent changed\n");
            drop(db);
            let db = Connection::open(&path)?;
            assert!(collect(&db, &parent, request).is_err());
            let request_id = request.to_string();
            let owner = identity(&parent)?;
            assert!(acknowledge(&db, &identity(&child)?, &request_id, result.clone()).is_err());
            assert!(acknowledge(&db, &owner, &key, result.clone()).is_err());
            for field in ["/attempt", "/finding", "/proposals/0/change/patch"] {
                let mut changed = result.clone();
                *changed.pointer_mut(field).unwrap() = json!("different");
                assert!(acknowledge(&db, &owner, &request_id, changed).is_err());
            }
            acknowledge(&db, &owner, &request_id, result.clone())?;
            assert!(acknowledge(&db, &owner, &request_id, result).is_err());
            assert!(collect(&db, &parent, request).is_err());
            assert!(open(&db, &parent).is_err());
        }
        Ok(())
    }

    #[test]
    fn reviews_narrow_permissions_and_automatic_approval_stays_with_its_agent() -> Result<()> {
        use Permission::*;
        let root = tempfile::tempdir()?;
        let mut parent = worker(Agent::Claude, root.path());
        parent.permissions = Some(Permissions::live(Agent::Claude, Auto));
        assert_eq!(
            Access::Review.inherited(&parent, Agent::Claude)?,
            Some(Plan)
        );
        assert_eq!(
            Access::Review.inherited(&parent, Agent::Codex)?,
            Some(ReadOnly)
        );
        assert_eq!(
            Access::Review.inherited(&parent, Agent::Antigravity)?,
            Some(Plan)
        );
        assert_eq!(Access::Review.inherited(&parent, Agent::Pi)?, None);
        assert_eq!(Access::Edit.inherited(&parent, Agent::Claude)?, Some(Auto));
        assert_eq!(
            Access::Edit.inherited(&parent, Agent::Antigravity)?,
            Some(Default)
        );
        assert_eq!(
            Access::Edit.inherited(&parent, Agent::Codex)?,
            Some(Workspace)
        );
        parent.permissions = Some(Permissions::live(Agent::Claude, Bypass));
        assert_eq!(
            Access::Edit.inherited(&parent, Agent::Claude)?,
            Some(Default)
        );
        parent.permissions = Some(Permissions::live(Agent::Claude, DontAsk));
        assert!(Access::Edit.inherited(&parent, Agent::Codex).is_err());
        assert_eq!(
            Access::Edit.inherited(&parent, Agent::Claude)?,
            Some(DontAsk)
        );
        Ok(())
    }

    #[test]
    fn editing_cannot_turn_a_read_only_child_into_a_writer() -> Result<()> {
        use Permission::*;
        let root = tempfile::tempdir()?;
        let db = Connection::open_in_memory()?;
        let parent = worker(Agent::Pi, root.path());
        let attempt = Attempt::begin(
            &db,
            &parent,
            Uuid::new_v4(),
            Agent::Codex,
            parent.model.as_ref().unwrap(),
            Access::Edit,
            &[],
        )?;
        let mut child = worker(Agent::Codex, attempt.workspace.path());
        child.worker = attempt.worker.clone();
        child.permissions = Some(Permissions::live(Agent::Codex, ReadOnly));
        assert!(attempt.restriction(&child).is_err());
        assert!(attempt.bind(&db, &child).is_err());
        child.permissions = Some(Permissions::live(Agent::Codex, Auto));
        assert_eq!(attempt.restriction(&child)?, Some(Workspace));
        assert!(attempt.bind(&db, &child).is_err());
        child.permissions = Some(Permissions::live(Agent::Codex, Workspace));
        attempt.bind(&db, &child)
    }

    #[test]
    fn permission_changes_cannot_expand_a_task_or_redirect_its_result() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let root = tempfile::tempdir()?;
        let mut parent = worker(Agent::Codex, root.path());
        let request = Uuid::new_v4();
        let start = |parent: &Status| {
            Attempt::begin(
                &db,
                parent,
                request,
                Agent::Claude,
                parent.model.as_ref().unwrap(),
                Access::Edit,
                &["example"],
            )
        };
        for mode in [Permission::ReadOnly, Permission::Unconfirmed] {
            parent.permissions = Some(Permissions::live(Agent::Codex, mode));
            assert!(start(&parent).is_err());
        }
        parent.permissions = Some(Permissions::live(Agent::Codex, Permission::Workspace));
        let attempt = start(&parent)?;
        let mut child = worker(Agent::Claude, attempt.workspace.path());
        child.worker = attempt.worker.clone();
        let initial = child.permissions.take();
        assert!(attempt.bind(&db, &child).is_err());
        for mode in [
            Permission::Plan,
            Permission::Bypass,
            Permission::AcceptEdits,
            Permission::Auto,
        ] {
            child.permissions = Some(Permissions::live(Agent::Claude, mode));
            assert!(attempt.bind(&db, &child).is_err());
        }
        child.permissions = initial;
        attempt.bind(&db, &child)?;
        child.permissions = Some(Permissions::live(Agent::Claude, Permission::AcceptEdits));
        assert!(
            attempt
                .finish(&db, &child, Outcome::Answer("wrong mode"))
                .is_err()
        );
        child.permissions = Some(Permissions::live(Agent::Claude, Permission::Default));
        attempt.finish(&db, &child, Outcome::Answer("verified"))?;
        parent.permissions = Some(Permissions::live(Agent::Codex, Permission::ReadOnly));
        assert!(collect(&db, &parent, request).is_err());
        parent.permissions = Some(Permissions::live(Agent::Codex, Permission::Workspace));
        assert_eq!(collect(&db, &parent, request)?["finding"], "verified");
        Ok(())
    }

    #[test]
    fn a_failed_commit_does_not_expose_a_result_for_delivery() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("attempts.sqlite3");
        let parent = worker(Agent::Pi, root.path());
        let db = Connection::open(&path)?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        let request = Uuid::new_v4();
        let attempt = Attempt::begin(
            &db,
            &parent,
            request,
            Agent::Pi,
            parent.model.as_ref().unwrap(),
            Access::Review,
            &[],
        )?;
        let mut child = worker(Agent::Pi, attempt.workspace.path());
        child.worker = attempt.worker.clone();
        attempt.bind(&db, &child)?;
        assert!(startup_failed(&db, &attempt.id, Agent::Pi).is_err());
        attempt.finish(&db, &child, Outcome::Cancelled)?;
        assert!(
            attempt
                .finish(&db, &child, Outcome::Answer("late"))
                .is_err()
        );
        let reader = Connection::open(&path)?;
        reader.execute_batch("BEGIN; SELECT * FROM attempts;")?;
        assert!(collect(&db, &parent, request).is_err());
        reader.execute_batch("COMMIT;")?;
        assert_eq!(collect(&db, &parent, request)?["outcome"], "cancelled");
        Ok(())
    }

    #[test]
    fn failed_preparation_leaves_no_launchable_reservation() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let root = tempfile::tempdir()?;
        let parent = worker(Agent::Pi, root.path());
        let request = Uuid::new_v4();
        let begin = |path| {
            Attempt::begin(
                &db,
                &parent,
                request,
                Agent::Pi,
                parent.model.as_ref().unwrap(),
                Access::Review,
                &[path],
            )
        };
        assert!(begin("../private").is_err());
        assert!(begin("example").is_err());
        let result = collect(&db, &parent, request)?;
        assert_eq!(result["outcome"], "failed");
        assert!(result.get("child").is_none());
        assert!(!result.to_string().contains("private"));
        assert_eq!(result["stage"], "startup");
        Ok(())
    }

    #[test]
    fn review_never_returns_changes_or_accepts_a_different_worker() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let root = tempfile::tempdir()?;
        let parent = worker(Agent::Pi, root.path());
        let request = Uuid::new_v4();
        let attempt = Attempt::begin(
            &db,
            &parent,
            request,
            Agent::Claude,
            parent.model.as_ref().unwrap(),
            Access::Review,
            &["example"],
        )?;
        let mut child = worker(Agent::Claude, root.path());
        child.worker = attempt.worker.clone();
        child.permissions = Some(Permissions::live(Agent::Claude, Permission::Plan));
        child.model.as_mut().unwrap().effort = Some("medium".into());
        assert!(attempt.bind(&db, &child).is_err());
        child.cwd = attempt.workspace.path().to_str().unwrap().into();
        child.permissions = Some(Permissions::live(Agent::Claude, Permission::Default));
        assert_eq!(attempt.restriction(&child)?, Some(Permission::Plan));
        assert!(attempt.bind(&db, &child).is_err());
        child.permissions = Some(Permissions::live(Agent::Claude, Permission::Plan));
        attempt.bind(&db, &child)?;
        child.model.as_mut().unwrap().effort = Some("high".into());
        assert!(attempt.finish(&db, &child, Outcome::Failed).is_err());
        child.model.as_mut().unwrap().effort = Some("medium".into());
        child.pid += 1;
        assert!(attempt.claim_prompt(&db, &child).is_err());
        assert!(
            attempt
                .finish(&db, &child, Outcome::Answer("stale"))
                .is_err()
        );
        child.pid -= 1;
        {
            let tx = db.unchecked_transaction()?;
            assert!(attempt.claim_prompt(&tx, &child).is_err());
        }
        attempt.claim_prompt(&db, &child)?;
        assert!(attempt.claim_prompt(&db, &child).is_err());
        fs::write(attempt.workspace.path().join("example"), "unexpected")?;
        assert!(
            attempt
                .finish(&db, &child, Outcome::Answer("unsafe"))
                .is_err()
        );
        attempt.finish(&db, &child, Outcome::Failed)?;
        let result = collect(&db, &parent, request)?;
        assert_eq!(result["outcome"], "failed");
        assert!(result.get("proposals").is_none());
        assert!(result.get("finding").is_none());
        Ok(())
    }
}
