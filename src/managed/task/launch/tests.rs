use std::{
    env, fs,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use super::*;
use crate::{
    Agent,
    managed::{
        task::{acknowledge, collect, identity},
        workers::{self, Activity},
    },
    storage,
};
use uuid::Uuid;

#[test]
#[ignore = "requires cargo build and all four native CLIs"]
fn native_workers() -> Result<()> {
    // Give the launcher, CLIs and database their own environment without
    // changing any other test thread's profile or credentials.
    if env::var_os("MAESTRO_OFFLINE_LAUNCH").is_some() {
        let root = env::current_dir()?;
        ensure!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ma-launch-")
                && env::home_dir().as_ref() == Some(&root)
                && storage::state_dir()? == root.join("state/maestro")
                && env::var("ANTHROPIC_BASE_URL")? == "http://127.0.0.1:1"
                && env::var("GOOGLE_GEMINI_BASE_URL")? == "http://127.0.0.1:1"
        );
        if let Ok(worker) = env::var("MAESTRO_OTHER_CLIENT") {
            let target = local::stop_target(&worker)?;
            ensure!(Path::new(&target.cwd).starts_with(root.join("tmp")));
            let (live, _) = local::verified(&target)?;
            let action = Action::SetModel(live.model.clone().unwrap());
            ensure!(matches!(managed::submit(&live, action)?, Reply::Rejected));
            if let Some(permissions) = &live.permissions {
                let action = Action::SetPermission(permissions.current);
                ensure!(matches!(managed::submit(&live, action)?, Reply::Rejected));
            }
            return Ok(());
        }
        return exercise();
    }
    let mut root = tempfile::Builder::new()
        .prefix("ma-launch-")
        .tempdir_in("/tmp")?;
    let dir = root.path().canonicalize()?;
    let binary = env::current_exe()?
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("ma");
    ensure!(binary.is_file(), "Run cargo build --locked first");
    let result = test_process()?
        .env_clear()
        .current_dir(&dir)
        .env("MAESTRO_OFFLINE_LAUNCH", binary)
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", &dir)
        .env("SHELL", "/bin/bash")
        .env("TMPDIR", dir.join("tmp"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("PI_CODING_AGENT_DIR", dir.join("pi"))
        .env("PI_OFFLINE", "1")
        .env("CODEX_HOME", dir.join("codex"))
        .env("CLAUDE_CONFIG_DIR", dir.join("claude"))
        .env("CLAUDE_CODE_TMPDIR", dir.join("tmp"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("ANTHROPIC_API_KEY", "isolated")
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
        .env("GEMINI_API_KEY", "isolated")
        .env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:1")
        .output()?;
    if !result.status.success() {
        root.disable_cleanup(true);
        anyhow::bail!(
            "Native fixture retained at {}\n{}{}",
            dir.display(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    ensure!(
        result.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    ensure!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    Ok(())
}

fn test_process() -> Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command.args([
        "--ignored",
        "--exact",
        "managed::task::launch::tests::native_workers",
        "--nocapture",
    ]);
    Ok(command)
}

fn model(agent: Agent) -> managed::Model {
    let (provider, id, effort) = match agent {
        Agent::Pi => ("isolated", "offline", Some("off")),
        Agent::Codex => ("isolated", "gpt-6-luna", Some("high")),
        Agent::Claude => ("firstParty", "claude-haiku-5-5", None),
        Agent::Antigravity => ("antigravity", "gemini-3.1-pro", Some("high")),
    };
    managed::Model {
        provider: provider.into(),
        id: id.into(),
        effort: effort.map(String::from),
    }
}

fn approval(agent: Agent, path: &Path) -> Result<Option<ClaudeWorkspace>> {
    if agent != Agent::Claude {
        return Ok(None);
    }
    // Only the fresh disposable directory named in the trust request is approved.
    let requested = ClaudeWorkspace::authorize(path.to_str().unwrap(), None).unwrap_err();
    Ok(Some(requested.downcast()?))
}

fn exercise() -> Result<()> {
    let root = env::current_dir()?;
    let binary = env::var_os("MAESTRO_OFFLINE_LAUNCH").unwrap();
    let binary = Path::new(&binary);
    ensure!(!root.join("project").exists());
    for name in [
        "project",
        "tmp",
        "pi",
        "codex",
        "claude",
        ".gemini/antigravity-cli",
    ] {
        fs::create_dir_all(name)?;
    }
    fs::write(
        "pi/models.json",
        r#"{"providers":{"isolated":{"baseUrl":"http://127.0.0.1:1/v1","api":"openai-completions","apiKey":"isolated","models":[{"id":"offline"}]}}}"#,
    )?;
    fs::write(
        "pi/settings.json",
        r#"{"defaultProvider":"isolated","defaultModel":"offline","retry":{"enabled":false}}"#,
    )?;
    fs::write(
        "codex/config.toml",
        r#"model_provider="isolated"
model_reasoning_effort="high"
sandbox_mode="workspace-write"
approval_policy="on-request"
[model_providers.isolated]
name="isolated"
base_url="http://127.0.0.1:1/v1"
wire_api="responses"
"#,
    )?;
    fs::write(
        ".gemini/antigravity-cli/settings.json",
        r#"{"modelProvider":"gemini"}"#,
    )?;
    let project = root.join("project");
    fs::write("project/example", "pending\n")?;
    fs::write("project/private", "other\n")?;
    for (agent, child) in [
        (Agent::Pi, Agent::Codex),
        (Agent::Codex, Agent::Claude),
        (Agent::Claude, Agent::Antigravity),
        (Agent::Antigravity, Agent::Pi),
    ] {
        let trust = approval(agent, &project)?;
        let start = local::Launch {
            id: &Uuid::new_v4().to_string(),
            agent,
            cwd: project.to_str().unwrap(),
            model: Some(&model(agent)),
            approval: trust.as_ref(),
            permission: Permission::Native,
            task_review: None,
        };
        let scope = managed::Delegation {
            project: start.cwd.into(),
            models: [(child.id().into(), model(child))].into(),
            files: vec!["example".into()],
            ..Default::default()
        };
        let worker = start.spawn(binary, Some(&scope))?;
        let parent = start
            .ready(&worker)
            .with_context(|| format!("Parent {agent:?}"))?;
        let result = run_child(&parent, child, binary).and_then(|_| {
            if agent == Agent::Pi {
                let config = fs::read_to_string("codex/config.toml")?;
                fs::write(
                    "codex/config.toml",
                    config.replace("workspace-write", "read-only"),
                )?;
                let rejected = reject_edit(&parent, binary);
                fs::write("codex/config.toml", config)?;
                rejected?;
            }
            Ok(())
        });
        if result.is_ok() {
            ensure!(matches!(
                managed::submit(&parent, Action::End(Vec::new()))?,
                Reply::Accepted
            ));
        } else if local::socket(agent, start.id)?
            .with_extension("stop")
            .exists()
        {
            local::stop(&parent)?;
        }
        assert!(worker.reaper.join().unwrap()?.success());
        result.with_context(|| format!("Child {child:?}"))?;
        assert!(local::discover()?.sessions.is_empty());
    }
    Ok(())
}

fn reject_edit(parent: &Session, binary: &Path) -> Result<()> {
    let db = storage::state()?;
    let status = current(parent)?;
    let task = Uuid::new_v4();
    let attempt = Attempt::begin(
        &db,
        &status,
        task,
        Agent::Codex,
        &model(Agent::Codex),
        Access::Edit,
        &["example"],
    )?;
    let dir = attempt.workspace.path().to_owned();
    let result = attempt.launch(&db, parent, binary, None);
    let error = match result {
        Err(error) => error,
        Ok(child) => {
            child.finish(&db, Outcome::Cancelled)?;
            anyhow::bail!("Read-only child accepted an edit")
        }
    };
    ensure!(
        error.to_string() == "Child does not permit editing",
        "{error}"
    );
    let result = collect(&db, &status, task)?;
    ensure!(result["stage"] == "startup" && result.get("child").is_none());
    acknowledge(&db, &identity(&status)?, &task.to_string(), result)?;
    ensure!(!dir.exists() && local::discover()?.sessions.len() == 1);
    Ok(())
}

fn run_child(parent: &Session, agent: Agent, binary: &Path) -> Result<()> {
    let db = storage::state()?;
    let status = current(parent)?;
    let task = Uuid::new_v4();
    let attempt = Attempt::begin(
        &db,
        &status,
        task,
        agent,
        &model(agent),
        Access::Review,
        &["example"],
    )?;
    let dir = attempt.workspace.path().to_owned();
    ensure!(
        matches!(
            managed::submit(parent, Action::End(Vec::new()))?,
            Reply::Rejected
        ),
        "An idle parent could end during child startup"
    );
    let child = attempt.launch(&db, parent, binary, approval(agent, &dir)?.as_ref())?;
    let run = (|| -> Result<Outcome<'static>> {
        ensure!(
            fs::read_to_string(dir.join("example"))? == "pending\n"
                && !dir.join("private").exists()
        );
        let target = &child.target;
        ensure!(
            matches!(
                managed::submit(parent, Action::End(Vec::new()))?,
                Reply::Rejected
            ),
            "An idle parent could end while supervising a child"
        );
        ensure!(model(agent).accepts(target.model.as_ref().unwrap()));
        ensure!(target.permissions.as_ref().map(|p| p.current) == child.attempt.permission);
        let other = test_process()?
            .env("MAESTRO_OTHER_CLIENT", &target.location)
            .output()?;
        ensure!(
            other.status.success()
                && other.stderr.is_empty()
                && String::from_utf8_lossy(&other.stdout).contains("1 passed"),
            "Unexpected client result: {other:?}"
        );
        let workers = workers::load(parent, &local::discover()?.sessions)?;
        ensure!(
            workers.len() == 1
                && workers[0].agent == agent
                && workers[0].activity == Activity::Waiting
        );
        ensure!(
            matches!(
                child.dispatch(&db, parent, "Review example.")?,
                Reply::Accepted
            ),
            "Not acknowledged"
        );
        ensure!(
            child
                .dispatch(&storage::state()?, parent, "Review example.")
                .is_err()
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(result) = child.completion()? {
                ensure!(
                    result == managed::completion::Completion::Failed,
                    "Unexpected terminal outcome"
                );
                return Ok(Outcome::Failed);
            }
            if Instant::now() >= deadline {
                let state = current(&child.target)?.state;
                ensure!(state == "working", "Unexpected offline state {state}");
                return Ok(Outcome::Cancelled);
            }
            thread::sleep(Duration::from_millis(100));
        }
    })();
    let outcome = match run {
        Ok(outcome) => outcome,
        Err(error) => {
            child.finish(&db, Outcome::Cancelled)?;
            return Err(error);
        }
    };
    child.finish(&db, outcome)?;
    ensure!(!dir.exists() && fs::read_to_string("project/example")? == "pending\n");
    ensure!(
        db.query_row("SELECT COUNT(*) FROM recent_projects", [], |r| r
            .get::<_, i64>(0))?
            == 1
    );
    ensure!(
        matches!(
            managed::submit(parent, Action::End(Vec::new()))?,
            Reply::Rejected
        ),
        "An idle parent could end with an uncollected result"
    );
    let reopened = storage::state()?;
    let result = collect(&reopened, &current(parent)?, task)?;
    ensure!(result["child"]["agent"] == agent.id() && result.get("proposals").is_none());
    ensure!(collect(&reopened, &status, task).is_err());
    acknowledge(&reopened, &identity(&status)?, &task.to_string(), result)?;
    Ok(())
}
