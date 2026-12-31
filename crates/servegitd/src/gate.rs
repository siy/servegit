//! What may become main. The queue asks `may_become_main` right before it moves the branch; nothing else moves it.

use crate::error::AppResult;
use crate::git;
use crate::merge;
use crate::queue::Place;
use crate::service::AppState;
use servegit_core::*;

impl AppState {
    /// `None`: this group's commit may become the branch. `Some(why)`: it may not. The caller holds the repository lock.
    /// The answer comes from the refs, the PRs, the approvals and the build as they are now, never from what the group
    /// was when it was put together.
    pub(crate) async fn may_become_main(&self, repo: &Repo, group: &QueueBatch) -> AppResult<Option<String>> {
        let repo = &self.get_repo_by_id(repo.id)?; // the rules of now, not those the pass began with
        let path = self.repo_path(&repo.org, &repo.name);
        let secs = self.config.git_timeout_secs;

        // A build of exactly this commit passed, and it was the last of the stages.
        let Some(job_id) = group.job_id else {
            return Ok(Some("no build".into()));
        };
        let job = self.get_job(job_id)?;
        if job.state != JobState::Passed || job.head_oid != group.head_oid || job.repo_id != repo.id {
            return Ok(Some(format!("no passed build of {}", group.head_oid)));
        }
        if !Place::of(&job).is_some_and(|p| p.is_last(&repo.config.queue)) {
            return Ok(Some("the build was not of the last stage as the stages are now".into()));
        }

        // The branch stands where the group was built on.
        let live = git::resolve_ref(&path, &format!("refs/heads/{}", group.branch), secs).await?;
        if live.as_deref() != Some(group.base_oid.as_str()) {
            return Ok(Some("the branch moved".into()));
        }

        // The group is one commit per PR and nothing else, from the base to the head.
        let mut below = group.base_oid.clone();
        for spec in &group.pr_specs {
            if merge::first_parent(&path, &spec.commit_oid, secs).await? != below {
                return Ok(Some(format!("commit of PR #{} does not stand on {below}", spec.number)));
            }
            below = spec.commit_oid.clone();
        }
        if below != group.head_oid || group.pr_specs.is_empty() {
            return Ok(Some("the head is not the commit of the last PR".into()));
        }

        // Every PR is open, at the head that was built, and approved at this content.
        for spec in &group.pr_specs {
            let pr = self.get_pr_row(repo.id, spec.number)?;
            if pr.state != PrState::Open || pr.base_branch != group.branch {
                return Ok(Some(format!("PR #{} is not open for this branch", spec.number)));
            }
            if pr.restacked_oid.as_deref().unwrap_or(&pr.head_oid) != spec.expected_head_oid {
                return Ok(Some(format!("PR #{} has another head now", spec.number)));
            }
            match self.get_pr_approval_status(repo, spec.number).await {
                Ok(status) if status.satisfied => {}
                Ok(_) => return Ok(Some(format!("PR #{} is not approved", spec.number))),
                // The group ends, and the next pass sets this PR aside.
                Err(e) => return Ok(Some(format!("the approval of PR #{} cannot be read: {}", spec.number, self.without_paths(&e)))),
            }
        }
        Ok(None)
    }
}
