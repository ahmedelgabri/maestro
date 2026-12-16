#[cfg(test)]
mod tests;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};

use super::{Access, Attempt, COMPLETE, INCOMPLETE, Outcome, identity, startup_failed};
use crate::{
    Session,
    managed::{self, Action, ClaudeWorkspace, Outcome as Reply, Permission, Status, local},
};

pub(super) fn current(target: &Session) -> Result<Status> {
    let id = target
        .location
        .strip_prefix("worker:")
        .context("Not local")?;
    let (status, _) = local::report(
        target.agent,
        id,
        local::socket(target.agent, id)?,
        managed::TIMEOUT,
    )?;
    ensure!(status.same_target(target), "Worker changed");
    Ok(status)
}

pub(super) struct Bound {
    attempt: Attempt,
    worker: local::Worker,
    target: Session,
}

impl Attempt {
    fn verify_parent(&self, db: &Connection, parent: &Session, phase: &str) -> Result<()> {
        let saved: String = db.query_row(
            "SELECT parent FROM attempts WHERE attempt = ? AND child_worker = ? AND phase = ?",
            params![self.id, self.worker, phase],
            |r| r.get(0),
        )?;
        ensure!(saved == identity(&current(parent)?)?, "Parent changed");
        Ok(())
    }

    pub(super) fn launch(
        mut self,
        db: &Connection,
        parent: &Session,
        binary: &Path,
        approval: Option<&ClaudeWorkspace>,
    ) -> Result<Bound> {
        let cwd = self
            .workspace
            .path()
            .to_str()
            .context("Invalid task directory")?
            .to_owned();
        let launch = local::Launch {
            id: &self.worker,
            agent: self.agent,
            cwd: &cwd,
            model: Some(&self.model),
            approval,
            permission: Permission::Native,
            task_review: Some(self.access == Access::Review),
        };
        let start = self
            .verify_parent(db, parent, "reserved")
            .and_then(|_| launch.spawn(binary, None));
        let worker = match start {
            Ok(worker) => worker,
            Err(error) => {
                startup_failed(db, &self.id, self.agent)?;
                return Err(error);
            }
        };
        self.workspace.worker_active(true);
        let setup = launch.ready(&worker).and_then(|target| {
            let target = self.configure(target)?;
            self.verify_parent(db, parent, "reserved")?;
            let status = current(&target)?;
            ensure!(
                status.model == target.model && status.permissions == target.permissions,
                "Child changed before binding"
            );
            self.bind(db, &status)?;
            Ok(target)
        });
        match setup {
            Ok(target) => Ok(Bound {
                attempt: self,
                target,
                worker,
            }),
            Err(error) => {
                self.shutdown(worker, None)?;
                startup_failed(db, &self.id, self.agent)?;
                Err(error)
            }
        }
    }

    fn configure(&self, mut target: Session) -> Result<Session> {
        ensure!(target.state == "idle", "Child is not ready");
        if !target.model.as_ref().is_some_and(|m| self.model.accepts(m)) {
            let Reply::Selected(model) =
                managed::submit(&target, Action::SetModel(self.model.clone()))?
            else {
                anyhow::bail!("Child model or effort unconfirmed");
            };
            target.model = Some(model);
        }
        let status = current(&target)?;
        ensure!(
            status.model == target.model && status.permissions == target.permissions,
            "Child configuration changed"
        );
        if let Some(mode) = self.restriction(&status)? {
            ensure!(
                matches!(
                    managed::submit(&target, Action::SetPermission(mode))?,
                    Reply::Accepted
                ),
                "Child permissions unconfirmed"
            );
            let (after, _) = local::verified(&target)?;
            ensure!(
                after.model == target.model
                    && after
                        .permissions
                        .as_ref()
                        .is_some_and(|p| p.current == mode),
                "Child configuration changed"
            );
            target = after;
        }
        Ok(target)
    }

    fn shutdown(&mut self, worker: local::Worker, bound: Option<&Session>) -> Result<()> {
        // The normal socket may never have produced a usable status. Only the
        // independent control socket of the reserved process can stop it.
        if !worker.reaper.is_finished() {
            let target = local::stop_target(&format!("worker:{}", self.worker))?;
            ensure!(
                target.agent == self.agent
                    && target.managed_pid == Some(worker.pid)
                    && Path::new(&target.cwd) == self.workspace.path()
                    && bound.is_none_or(|session| session.same_target(&target)),
                "Unverified child shutdown"
            );
            local::stop(&target)?;
        }
        worker
            .reaper
            .join()
            .map_err(|_| anyhow::anyhow!("Worker exit unknown"))??;
        self.workspace.worker_active(false);
        Ok(())
    }
}

impl Bound {
    pub(super) fn dispatch(&self, db: &Connection, parent: &Session, task: &str) -> Result<Reply> {
        ensure!(!task.trim().is_empty(), "Empty task");
        self.attempt.verify_parent(db, parent, "running")?;
        let status = current(&self.target)?;
        ensure!(
            status.state == "idle"
                && status.model == self.target.model
                && status.permissions == self.target.permissions,
            "Child changed"
        );
        let files = serde_json::to_string(&self.attempt.workspace.paths())?;
        let instruction = match self.attempt.access {
            Access::Review => {
                "Review only. Do not write files, including reports. Return the review in your \
                 answer even if the task asks for a report file. Read the assigned files first. \
                 Cite relative paths. Verify line numbers against numbered source (count blank \
                 lines); otherwise name the symbol or quote the relevant code instead."
            }
            Access::Edit => "Edit only the authorized files in this private copy.",
        };
        let read_hint = match (self.attempt.agent, &self.attempt.access) {
            (crate::Agent::Codex, Access::Review) => {
                " Read-only prohibits writes, not reads. If there is no dedicated file reader, \
                 use a permitted read-only shell command (tools.exec_command via functions.exec \
                 when available). Do not request broader access."
            }
            _ => "",
        };
        self.attempt.claim_prompt(db, &status)?;
        let action = Action::Prompt {
            text: format!(
                "{instruction}{read_hint}\nAuthorized paths relative to your working directory: {files}\n\n\
                 Task from the parent:\n{task}\n\nUse only the authorized paths in your own working \
                 directory. If the task mentions an absolute parent path, work on the matching \
                 relative copy instead. Do not access the parent directory.\n\nStart your final answer with exactly one status line: \
                 {COMPLETE} only if you performed the full task, or {INCOMPLETE} if blocked or partial. \
                 On subsequent lines summarize what you checked or changed, findings and any limitations."
            ),
            model: status.model.context("Unknown child model")?,
            skill: None,
        };
        managed::submit(&self.target, action)
    }

    pub(super) fn completion(&self) -> Result<Option<managed::completion::Completion>> {
        let (live, mut stream) = local::verified(&self.target)?;
        ensure!(
            live.model == self.target.model && live.permissions == self.target.permissions,
            "Child configuration changed"
        );
        managed::send(stream.get_mut(), &Action::TaskResult)?;
        managed::receive(&mut stream)
    }

    pub(super) fn monitor(self, db: &Connection) -> Result<()> {
        use managed::completion::Completion;
        loop {
            let outcome = match self.completion()? {
                Some(outcome) => outcome,
                None => {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                }
            };
            return self.finish(
                db,
                match &outcome {
                    Completion::Completed(text) => Outcome::Answer(text),
                    Completion::Cancelled => Outcome::Cancelled,
                    Completion::Failed => Outcome::Failed,
                },
            );
        }
    }

    pub(super) fn finish(mut self, db: &Connection, outcome: Outcome) -> Result<()> {
        let status = current(&self.target);
        self.attempt.shutdown(self.worker, Some(&self.target))?;
        let status = status?;
        if matches!(outcome, Outcome::Answer(_)) && status.state != "idle" {
            return self.attempt.finish(db, &status, Outcome::Failed);
        }
        self.attempt.finish(db, &status, outcome)
    }
}
