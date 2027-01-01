//! `GET /repos/{org}/{repo}/status`: the whole pipeline in one answer. Times are ages in seconds by the server's clock.

use crate::types::JobKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStatus {
    /// The default branch.
    pub branch: String,
    /// What needs somebody; empty if nothing does.
    pub needs: Vec<Need>,
    /// Absent while the branch has no commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Since the last PR landed on the branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed_secs_ago: Option<u64>,
    /// PRs which landed on the branch in the last 24 hours.
    pub landed_in_a_day: u64,
    /// Groups of the queue under test, of every branch.
    pub groups: Vec<GroupStatus>,
    /// Entries of the queue which are in no group.
    pub behind: Waiting,
    /// Builds other than the queue's.
    pub running: Vec<RunningBuild>,
    pub waiting: Waiting,
    /// Absent if the asker may not see them: only an admin may.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builders: Option<Vec<BuilderStatus>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Waiting {
    pub count: u64,
    pub longest_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Need {
    QueuePaused,
    /// The repository has its queue switched off, and PRs are in it.
    QueueOff,
    /// Builds of one kind wait, and no builder for them has asked for work lately.
    NoBuilder {
        builds: JobKind,
        waiting: Waiting,
        /// One would be there for them, but is paused.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paused: bool,
    },
    /// Not heard for longer than a lease. Only an admin gets this.
    SilentBuilder {
        name: String,
        /// Absent for a builder which has never been heard.
        #[serde(skip_serializing_if = "Option::is_none")]
        heard_secs_ago: Option<u64>,
    },
    /// A group whose build ended without a verdict and has not got one since.
    LostBuild { job: i64, prs: Vec<i64>, error: String, attempts: u32, max_attempts: u32 },
    /// PRs in the queue which wait for a `reviewer`, an `author` or an `admin`, the longest first.
    Waits { by: String, prs: Vec<WaitingPr> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitingPr {
    pub number: i64,
    pub author: String,
    /// Since the queue last changed what it says about the PR.
    pub secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupStatus {
    pub branch: String,
    pub prs: Vec<i64>,
    pub job: i64,
    pub stage: String,
    /// Since the group was put together.
    pub secs: u64,
    /// Absent while its build waits for a builder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningBuild {
    pub job: i64,
    pub builds: JobKind,
    /// The head branch of the PR, or else the commit.
    pub what: String,
    pub secs: u64,
    pub builder: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuilderStatus {
    pub name: String,
    /// It runs a job, of any repository.
    pub busy: bool,
    /// It is given no new job. Then it is not told as silent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heard_secs_ago: Option<u64>,
}
