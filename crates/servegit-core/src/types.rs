use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

pub const ZERO_OID: &str = "0000000000000000000000000000000000000000";
pub const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

// ---------------------------------------------------------------------------
// Principals, Keys, Tokens, Memberships
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    User,
    Agent,
    Service,
}

impl PrincipalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Service => "service",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "agent" => Some(Self::Agent),
            "service" => Some(Self::Service),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoRole {
    Read,
    CiWorker,
    Write,
    Land,
    Admin,
}

impl RepoRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::CiWorker => "ci_worker",
            Self::Write => "write",
            Self::Land => "land",
            Self::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "ci_worker" => Some(Self::CiWorker),
            "write" => Some(Self::Write),
            "land" => Some(Self::Land),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn can_read(self) -> bool {
        true
    }

    pub fn can_write(self) -> bool {
        matches!(self, Self::Write | Self::Land | Self::Admin)
    }

    pub fn can_land(self) -> bool {
        matches!(self, Self::Land | Self::Admin)
    }

    pub fn can_work_ci(self) -> bool {
        matches!(self, Self::CiWorker | Self::Admin)
    }

    pub fn is_admin(self) -> bool {
        matches!(self, Self::Admin)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TokenScope {
    #[serde(rename = "repo:read")]
    RepoRead,
    #[serde(rename = "repo:write")]
    RepoWrite,
    #[serde(rename = "branch:land")]
    BranchLand,
    #[serde(rename = "ci:worker")]
    CiWorker,
    /// To take the backup of the whole server, and nothing else.
    #[serde(rename = "backup")]
    Backup,
    #[serde(rename = "admin")]
    Admin,
}

impl TokenScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepoRead => "repo:read",
            Self::RepoWrite => "repo:write",
            Self::BranchLand => "branch:land",
            Self::CiWorker => "ci:worker",
            Self::Backup => "backup",
            Self::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "repo:read" => Some(Self::RepoRead),
            "repo:write" => Some(Self::RepoWrite),
            "branch:land" => Some(Self::BranchLand),
            "ci:worker" => Some(Self::CiWorker),
            "backup" => Some(Self::Backup),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn implies(self, needed: Self) -> bool {
        self == Self::Admin
            || self == needed
            || (self == Self::RepoWrite && needed == Self::RepoRead)
            || (self == Self::BranchLand && needed == Self::RepoRead)
            || (self == Self::CiWorker && needed == Self::RepoRead)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Principal {
    pub id: i64,
    pub name: String,
    pub kind: PrincipalKind,
    pub is_admin: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoAmI {
    pub principal: Principal,
    pub scopes: Vec<TokenScope>,
}

/// What a client of git over ssh has to know the server by.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshHostKey {
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatePrincipalRequest {
    pub name: String,
    pub kind: PrincipalKind,
    #[serde(default)]
    pub is_admin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddSshKeyRequest {
    pub title: String,
    pub public_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveSshKeyRequest {
    /// Its title or fingerprint.
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshKey {
    pub id: i64,
    pub principal_id: i64,
    pub title: String,
    pub key_type: String,
    pub fingerprint: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTokenRequest {
    pub name: String,
    pub scopes: Vec<TokenScope>,
    #[serde(default)]
    pub expires_in_secs: Option<u64>,
    /// The kinds of jobs it may claim; `JobKind::CLAIMED_BY_DEFAULT` when absent.
    #[serde(default)]
    pub kinds: Option<Vec<JobKind>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedToken {
    pub id: i64,
    pub name: String,
    pub token: String,
    pub scopes: Vec<TokenScope>,
    pub kinds: Vec<JobKind>,
    pub expires_at: Option<i64>,
    pub created_at: i64,
}

/// What the server tells about a token. The token itself is shown once, when it is made.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiToken {
    pub id: i64,
    pub principal: String,
    pub name: String,
    pub scopes: Vec<TokenScope>,
    /// The kinds of jobs it may claim, if its scopes let it claim any.
    pub kinds: Vec<JobKind>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
    /// Right to the minute.
    pub last_used_at: Option<i64>,
    /// Set while its principal is disabled: the token is void, whatever the rest says.
    pub principal_disabled_at: Option<i64>,
    /// Set while its principal is paused: the token is good for everything, but it is given no new job.
    #[serde(default)]
    pub principal_paused_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevokeTokenRequest {
    Id(i64),
    /// Refused when several valid tokens have this name.
    Name(String),
}

// ---------------------------------------------------------------------------
// Repositories
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeDriverKind {
    PomXml,
    UniqueLines,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeDriverRule {
    pub path_glob: String,
    pub driver: MergeDriverKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathApprovalRule {
    pub path_glob: String,
    #[serde(default = "default_required_approvals")]
    pub required_count: u32,
    #[serde(default)]
    pub required_approvers: Vec<String>,
    /// Files whose edit by hand does not end an approval for this rule. Empty: every such edit ends it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_edits_allowed: Vec<String>,
}

impl PathApprovalRule {
    /// Does an approval of `approver` still count for this rule after `hand_edited` was changed?
    pub fn counts(&self, approver: &str, hand_edited: &[String]) -> bool {
        // Where the named ones fill the number, the approval of somebody else says nothing.
        let asked = self.required_approvers.is_empty()
            || self.required_approvers.iter().any(|a| a == approver)
            || self.required_count as usize > self.required_approvers.len();
        hand_edited.is_empty()
            || (asked && hand_edited.iter().all(|p| self.hand_edits_allowed.iter().any(|g| glob_match(g, p))))
    }
}

fn default_required_approvals() -> u32 {
    1
}

/// One build a group has to pass; `profile` is what a runner is asked to run for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStageConfig {
    pub name: String,
    pub profile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default = "default_max_batch_size")]
    pub max_batch_size: u32,
    #[serde(default = "default_max_speculative_batches")]
    pub max_speculative_batches: u32,
    /// Built one after the other, all on the same commit; the branch moves when the last one is green.
    /// Default: one stage, `merge`.
    #[serde(default = "default_queue_stages")]
    pub stages: Vec<QueueStageConfig>,
    /// How often a stage is built again when only tests known as flaky failed. Default: 1; 0 is never.
    #[serde(default = "default_max_flaky_retries")]
    pub max_flaky_retries: u32,
}

fn default_true() -> bool {
    true
}
fn default_max_batch_size() -> u32 {
    8
}
fn default_max_speculative_batches() -> u32 {
    2
}
fn default_queue_stages() -> Vec<QueueStageConfig> {
    vec![QueueStageConfig { name: "merge".into(), profile: "merge".into() }]
}
fn default_max_flaky_retries() -> u32 {
    1
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            paused: false,
            max_batch_size: default_max_batch_size(),
            max_speculative_batches: default_max_speculative_batches(),
            stages: default_queue_stages(),
            max_flaky_retries: default_max_flaky_retries(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfig {
    #[serde(default = "default_protected_branches")]
    pub protected_branches: Vec<String>,
    #[serde(default = "default_max_active_trials_per_agent")]
    pub max_active_trials_per_agent: u32,
    #[serde(default = "default_max_concurrent_trials")]
    pub max_concurrent_trials: u32,
    #[serde(default = "default_max_variants_per_trial")]
    pub max_variants_per_trial: u32,
    #[serde(default = "default_max_non_admin_trial_priority")]
    pub max_non_admin_trial_priority: i32,
    #[serde(default = "default_changed_files_limit")]
    pub changed_files_limit: u32,
    #[serde(default = "default_lease_timeout_secs")]
    pub lease_timeout_secs: u64,
    #[serde(default = "default_max_attempts")]
    pub default_max_attempts: u32,
    #[serde(default = "default_max_runner_faults")]
    pub max_runner_faults: u32,
    #[serde(default = "default_trial_ref_retention_secs")]
    pub trial_ref_retention_secs: u64,
    #[serde(default)]
    pub approval_rules: Vec<PathApprovalRule>,
    #[serde(default)]
    pub merge_drivers: Vec<MergeDriverRule>,
    #[serde(default)]
    pub queue: QueueConfig,
}

fn default_protected_branches() -> Vec<String> {
    vec!["main".to_string()]
}
fn default_max_active_trials_per_agent() -> u32 {
    4
}
fn default_max_concurrent_trials() -> u32 {
    4
}
fn default_max_variants_per_trial() -> u32 {
    16
}
fn default_max_non_admin_trial_priority() -> i32 {
    20
}
fn default_changed_files_limit() -> u32 {
    500
}
fn default_lease_timeout_secs() -> u64 {
    120
}
fn default_max_attempts() -> u32 {
    3
}
fn default_max_runner_faults() -> u32 {
    10
}
fn default_trial_ref_retention_secs() -> u64 {
    86_400
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            protected_branches: default_protected_branches(),
            max_active_trials_per_agent: default_max_active_trials_per_agent(),
            max_concurrent_trials: default_max_concurrent_trials(),
            max_variants_per_trial: default_max_variants_per_trial(),
            max_non_admin_trial_priority: default_max_non_admin_trial_priority(),
            changed_files_limit: default_changed_files_limit(),
            lease_timeout_secs: default_lease_timeout_secs(),
            default_max_attempts: default_max_attempts(),
            max_runner_faults: default_max_runner_faults(),
            trial_ref_retention_secs: default_trial_ref_retention_secs(),
            approval_rules: Vec::new(),
            merge_drivers: Vec::new(),
            queue: QueueConfig::default(),
        }
    }
}

/// O(P * S) iterative DP glob matcher supporting `*` (non-`/` wildcard), `**` (recursive wildcard), and `?`.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let mut pat: Vec<&str> = Vec::new();
    for seg in pattern.split('/') {
        if seg == "**" && pat.last() == Some(&"**") {
            continue;
        }
        pat.push(seg);
    }
    let seg: Vec<&str> = path.split('/').collect();
    let m = pat.len();
    let n = seg.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=n {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=n {
                if dp[i - 1][j - 1] && glob_part(pat[i - 1], seg[j - 1]) {
                    dp[i][j] = true;
                }
            }
        }
    }
    dp[m][n]
}

fn glob_part(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while ti < t.len() {
        // The star first: a name may hold a `*` itself, and that one must not use up the star of the pattern.
        if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub id: i64,
    pub org: String,
    pub name: String,
    pub default_branch: String,
    pub config: RepoConfig,
    pub created_at: i64,
}

impl Repo {
    /// Those of the configuration and always the default branch: only the queue moves them.
    pub fn protected_branches(&self) -> BTreeSet<&str> {
        self.config.protected_branches.iter().chain([&self.default_branch]).map(String::as_str).collect()
    }

    /// Case-insensitive protected branch check to prevent APFS / case-folding bypasses.
    pub fn is_protected_branch(&self, branch: &str) -> bool {
        self.protected_branches().iter().any(|b| b.eq_ignore_ascii_case(branch))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRepoRequest {
    #[serde(default)]
    pub org: Option<String>,
    pub name: String,
    #[serde(default)]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub config: Option<RepoConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetMemberRequest {
    pub role: RepoRole,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetBranchOwnerRequest {
    pub branch: String,
    pub principal: String,
}

// ---------------------------------------------------------------------------
// Changed Files
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedFilesSummary {
    pub base_oid: String,
    pub head_oid: String,
    pub truncated: bool,
    pub files: Vec<ChangedFile>,
}

// ---------------------------------------------------------------------------
// Pull Requests & Atomic Branch Land
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

impl PrState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "merged" => Some(Self::Merged),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    #[default]
    Squash,
    Merge,
    Rebase,
}

impl MergeStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Squash => "squash",
            Self::Merge => "merge",
            Self::Rebase => "rebase",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "squash" => Some(Self::Squash),
            "merge" => Some(Self::Merge),
            "rebase" => Some(Self::Rebase),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRequest {
    pub id: i64,
    pub repo_id: i64,
    pub number: i64,
    pub author: String,
    pub title: String,
    pub body: String,
    pub state: PrState,
    pub base_branch: String,
    pub head_branch: String,
    pub base_oid: String,
    pub head_oid: String,
    pub merge_strategy: MergeStrategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depends_on_pr: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_base_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restacked_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_commit_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    pub meta: Value,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<ChangedFilesSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatePullRequest {
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub head_branch: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub merge_strategy: MergeStrategy,
    #[serde(default)]
    pub depends_on_pr: Option<i64>,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Active,
    CarriedOver,
    Cancelled,
    Revoked,
}

impl ApprovalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::CarriedOver => "carried_over",
            Self::Cancelled => "cancelled",
            Self::Revoked => "revoked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "carried_over" => Some(Self::CarriedOver),
            "cancelled" => Some(Self::Cancelled),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }

    pub fn is_valid(self) -> bool {
        matches!(self, Self::Active | Self::CarriedOver)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrApproval {
    pub id: i64,
    pub pr_number: i64,
    pub approver: String,
    pub orig_base_oid: String,
    pub orig_base_tree_oid: String,
    pub orig_head_oid: String,
    pub orig_head_tree_oid: String,
    pub verified_head_oid: String,
    pub state: ApprovalState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Files which differ from what this approval would give on the present base.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_edited_paths: Vec<String>,
    /// The rules, by their `path_glob`, for which the approval no longer counts because of these files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_counting_for: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovePrRequest {
    #[serde(default)]
    pub expected_head_oid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalMissingRule {
    pub path_glob: String,
    pub needed: u32,
    pub have: u32,
    pub missing_approvers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalStatus {
    pub pr_number: i64,
    pub satisfied: bool,
    pub valid_approvers: Vec<String>,
    pub missing_rules: Vec<ApprovalMissingRule>,
    pub approvals: Vec<PrApproval>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionDiffResponse {
    pub pr_number: i64,
    pub has_resolution_delta: bool,
    pub diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub schema_version: u32,
    pub created_at: i64,
    /// `<org>/<name>`
    pub repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupVerifyResult {
    pub ok: bool,
    pub schema_version: u32,
    pub repos_verified: usize,
    pub objects_verified: usize,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// Merge Queue & Flaky Tests (Milestone 3)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueEntryState {
    Waiting,
    Queued,
    InBatch,
    Merged,
    Evicted,
    Dequeued,
}

impl QueueEntryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Queued => "queued",
            Self::InBatch => "in_batch",
            Self::Merged => "merged",
            Self::Evicted => "evicted",
            Self::Dequeued => "dequeued",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "waiting" => Some(Self::Waiting),
            "queued" => Some(Self::Queued),
            "in_batch" => Some(Self::InBatch),
            "merged" => Some(Self::Merged),
            "evicted" => Some(Self::Evicted),
            "dequeued" => Some(Self::Dequeued),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnqueuePrRequest {
    #[serde(default = "default_priority")]
    pub priority: i32,
    /// An admin's word: also if it closes an issue that somebody else has claimed.
    #[serde(default)]
    pub despite_claim: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub id: i64,
    pub repo_id: i64,
    pub branch: String,
    pub pr_number: i64,
    pub priority: i32,
    pub original_enqueued_at: i64,
    pub state: QueueEntryState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<String>,
    pub action_required_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eviction_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eviction_details: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<i64>,
    /// Largest group this entry may be in; halved with every red group it was part of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_max: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// It waits for a build of the queue, and no builder for the queue is there. Only in the answer about one entry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_builder: bool,
    /// With `no_builder`: one would be there for it, but is paused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builders_paused: bool,
    /// `paused` or `disabled`: the queue does nothing for it until an admin says so. Only in the answer about one entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchPrSpec {
    pub number: i64,
    pub expected_head_oid: String,
    pub commit_oid: String,
    pub changed_files: ChangedFilesSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueBatch {
    pub id: i64,
    pub repo_id: i64,
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_batch_id: Option<i64>,
    pub base_oid: String,
    pub head_oid: String,
    pub target_ref: String,
    pub pr_specs: Vec<BatchPrSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<i64>,
    pub state: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueStatusResponse {
    pub branch: String,
    pub paused: bool,
    /// Absent in the answer of an older server.
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub active_batches: Vec<QueueBatch>,
    pub entries: Vec<QueueEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateFlakyTestRequest {
    pub test_name: String,
    #[serde(default)]
    pub associated_paths: Vec<String>,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlakyTestEntry {
    pub id: i64,
    pub repo_id: i64,
    pub test_name: String,
    pub associated_paths: Vec<String>,
    pub expires_at: i64,
    pub hit_count: u32,
    pub created_by: String,
    pub created_at: i64,
}

// ---------------------------------------------------------------------------
// Per-Repo Issues (Milestone 4)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    Open,
    Closed,
}

impl IssueState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Issue {
    pub id: i64,
    pub repo_id: i64,
    pub number: i64,
    pub author: String,
    pub title: String,
    pub body: String,
    pub state: IssueState,
    pub labels: Vec<String>,
    pub blocked_by: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_expires_at: Option<i64>,
    pub meta: Value,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateIssueRequest {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub blocked_by: Vec<i64>,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateIssueRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: Option<IssueState>,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    #[serde(default)]
    pub blocked_by: Option<Vec<i64>>,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimIssueRequest {
    #[serde(default = "default_claim_ttl_secs")]
    pub ttl_secs: u64,
}

fn default_claim_ttl_secs() -> u64 {
    1800
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueComment {
    pub id: i64,
    pub issue_number: i64,
    pub author: String,
    pub body: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateCommentRequest {
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdatePullRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub state: Option<PrState>,
    #[serde(default)]
    pub merge_strategy: Option<MergeStrategy>,
    #[serde(default)]
    pub meta: Option<Value>,
    /// The PR it stands on from now on; `null`: on none. Absent: as it is.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "named")]
    pub depends_on_pr: Option<Option<i64>>,
}

/// A field which is there, also as `null`, is another thing than one which is not.
fn named<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandPrSpec {
    pub number: i64,
    pub expected_head_oid: String,
    /// The commit this PR became.
    pub commit_oid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandBranchResponse {
    pub branch: String,
    pub old_oid: String,
    pub new_oid: String,
    pub merged_prs: Vec<i64>,
    pub ref_op_id: i64,
}

// ---------------------------------------------------------------------------
// Unified Build Jobs (Trials, PR Checks, Queue Stages)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Trial,
    PrCheck,
    QueueStage,
}

impl JobKind {
    /// Not the builds which decide what enters a protected branch: an admin gives those by name.
    pub const CLAIMED_BY_DEFAULT: [Self; 2] = [Self::Trial, Self::PrCheck];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trial => "trial",
            Self::PrCheck => "pr_check",
            Self::QueueStage => "queue_stage",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "trial" => Some(Self::Trial),
            "pr_check" => Some(Self::PrCheck),
            "queue_stage" => Some(Self::QueueStage),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    PendingRef,
    Queued,
    Running,
    Cancelling,
    Passed,
    Failed,
    InfraError,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingRef => "pending_ref",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Cancelling => "cancelling",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::InfraError => "infra_error",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending_ref" => Some(Self::PendingRef),
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "cancelling" => Some(Self::Cancelling),
            "passed" => Some(Self::Passed),
            "failed" => Some(Self::Failed),
            "infra_error" => Some(Self::InfraError),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Passed | Self::Failed | Self::InfraError | Self::Cancelled
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialVariantInput {
    pub name: String,
    pub commit_oid: String,
    #[serde(default)]
    pub expect_fail: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTrialRequest {
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub commit_oid: Option<String>,
    #[serde(default)]
    pub expect_fail: Vec<String>,
    #[serde(default)]
    pub variants: Option<Vec<TrialVariantInput>>,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub supersede_key: Option<String>,
    #[serde(default)]
    pub meta: Option<Value>,
}

fn default_profile() -> String {
    "quick".to_string()
}
fn default_priority() -> i32 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobVariant {
    pub index: usize,
    pub name: String,
    pub commit_oid: String,
    pub target_ref: String,
    #[serde(default)]
    pub expect_fail: Vec<String>,
    pub changed_files: ChangedFilesSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantReportInput {
    pub index: usize,
    /// What was really built: `HEAD` and `HEAD^{tree}` of the runner's working copy.
    pub commit_oid: String,
    pub tree_oid: String,
    #[serde(default)]
    pub compiler_errors: Vec<String>,
    pub test_runner_completed: bool,
    #[serde(default)]
    pub failed_tests: Vec<String>,
    #[serde(default)]
    pub infra_error: bool,
    #[serde(default)]
    pub first_error: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub log_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluatedVariantResult {
    pub index: usize,
    pub name: String,
    pub passed: bool,
    pub infra_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub compiler_errors: Vec<String>,
    pub test_runner_completed: bool,
    #[serde(default)]
    pub failed_tests: Vec<String>,
    #[serde(default)]
    pub expect_fail: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_error: Option<String>,
    #[serde(default)]
    pub variant_results: Vec<EvaluatedVariantResult>,
}

/// Authoritative server-side evaluation of a single variant report against its `expect_fail` contract.
pub fn evaluate_variant(variant: &JobVariant, report: &VariantReportInput) -> EvaluatedVariantResult {
    let expected: BTreeSet<&str> = variant.expect_fail.iter().map(|s| s.as_str()).collect();
    let actual: BTreeSet<&str> = report.failed_tests.iter().map(|s| s.as_str()).collect();

    let (passed, failure_reason) = if report.infra_error {
        (false, Some("infra_error".to_string()))
    } else if !report.compiler_errors.is_empty() {
        (false, Some("compiler_errors".to_string()))
    } else if !report.test_runner_completed {
        (false, Some("build_failed".to_string())) // whether its tests ran to the end is not known
    } else if expected.is_empty() {
        if actual.is_empty() {
            (true, None)
        } else {
            (
                false,
                Some(format!("unexpected test failures: {:?}", actual)),
            )
        }
    } else if actual == expected {
        (true, None)
    } else {
        let missing: Vec<&str> = expected.difference(&actual).copied().collect();
        let unexpected: Vec<&str> = actual.difference(&expected).copied().collect();
        (
            false,
            Some(format!(
                "expect_fail mismatch (missing: {:?}, unexpected: {:?})",
                missing, unexpected
            )),
        )
    };

    EvaluatedVariantResult {
        index: variant.index,
        name: variant.name.clone(),
        passed,
        infra_error: report.infra_error,
        failure_reason,
        compiler_errors: report.compiler_errors.clone(),
        test_runner_completed: report.test_runner_completed,
        failed_tests: report.failed_tests.clone(),
        expect_fail: variant.expect_fail.clone(),
        first_error: report.first_error.clone(),
        summary: report.summary.clone(),
        log_url: report.log_url.clone(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    pub repo_id: i64,
    pub repo: String,
    pub kind: JobKind,
    pub requested_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_id: Option<i64>,
    pub priority: i32,
    pub profile: String,
    pub base_oid: String,
    pub head_oid: String,
    pub variants: Vec<JobVariant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersede_key: Option<String>,
    pub state: JobState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<i64>,
    pub attempt: u32,
    pub max_attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<JobResult>,
    pub meta: Value,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// It waits, and no builder with a valid key for jobs of its kind in its repository has used it for ten minutes. Only in
    /// the answer about one job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_builder: bool,
    /// With `no_builder`: one would be there for it, but is paused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builders_paused: bool,
}

// ---------------------------------------------------------------------------
// Worker Protocol
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimJobRequest {
    pub worker_id: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub kinds: Option<Vec<JobKind>>,
    #[serde(default)]
    pub profiles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimedJob {
    pub job: Job,
    pub lease_token: String,
    pub lease_expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub worker_id: String,
    pub lease_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub cancelled: bool,
    pub lease_expires_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerOutcome {
    Completed,
    InfraError,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportJobRequest {
    pub worker_id: String,
    pub lease_token: String,
    pub outcome: WorkerOutcome,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub first_error: Option<String>,
    #[serde(default)]
    pub variant_results: Vec<VariantReportInput>,
    /// The build's output, kept beside the job.
    #[serde(default)]
    pub log: Option<String>,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Header of every answer of `/api/v1/events`: the number of the server's newest event. After a restore from a backup it
/// can be lower than the one a client has seen last.
pub const NEWEST_EVENT: &str = "servegit-newest-event";
/// Beside it: when the event that the client asks from was made (ms), or the newest one if that is older. A restored
/// server gives the same numbers again, but not at the same time: so a client sees that its last event is not there any
/// more, however the data came back, and though the server is past that number. Not there if there is no such event.
pub const EVENT_TIME: &str = "servegit-event-time";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub event_type: String,
    pub entity_type: String,
    pub entity_id: String,
    pub payload: Value,
    pub created_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_variant(expect_fail: Vec<&str>) -> JobVariant {
        JobVariant {
            index: 0,
            name: "v0".into(),
            commit_oid: "a".repeat(40),
            target_ref: "refs/trials/1/v0".into(),
            expect_fail: expect_fail.into_iter().map(String::from).collect(),
            changed_files: ChangedFilesSummary {
                base_oid: "b".repeat(40),
                head_oid: "a".repeat(40),
                truncated: false,
                files: vec![],
            },
        }
    }

    #[test]
    fn a_star_in_a_name_does_not_use_up_the_star_of_the_pattern() {
        for (glob, path) in [
            ("src/*", "src/*evil.rs"),
            ("src/*", "src/**"),
            ("src/*.rs", "src/*.rs.rs"),
            ("src/a*b", "src/a*xb"),
            ("src/?x", "src/*x"),
            ("**/DESIGN*", "a/DESIGN*.md"),
        ] {
            assert!(glob_match(glob, path), "{glob} does not match {path}");
        }
        for (glob, path) in [("src/*", "src/*/a"), ("src/*.rs", "src/*.md"), ("src/a", "src/*")] {
            assert!(!glob_match(glob, path), "{glob} matches {path}");
        }
    }

    #[test]
    fn expect_fail_requires_exact_set_and_clean_compile() {
        let v = dummy_variant(vec!["TestA#bug"]);

        // Exact match + clean compile + completed -> pass
        let ok = evaluate_variant(
            &v,
            &VariantReportInput {
                index: 0,
                commit_oid: String::new(),
                tree_oid: String::new(),
                compiler_errors: vec![],
                test_runner_completed: true,
                failed_tests: vec!["TestA#bug".into()],
                infra_error: false,
                first_error: None,
                summary: None,
                log_url: None,
            },
        );
        assert!(ok.passed);

        // Extra unexpected failure -> FAIL (no silent false pass!)
        let extra = evaluate_variant(
            &v,
            &VariantReportInput {
                index: 0,
                commit_oid: String::new(),
                tree_oid: String::new(),
                compiler_errors: vec![],
                test_runner_completed: true,
                failed_tests: vec!["TestA#bug".into(), "TestB#regression".into()],
                infra_error: false,
                first_error: None,
                summary: None,
                log_url: None,
            },
        );
        assert!(!extra.passed);

        // Compiler error even if expected test failed -> FAIL
        let compile_err = evaluate_variant(
            &v,
            &VariantReportInput {
                index: 0,
                commit_oid: String::new(),
                tree_oid: String::new(),
                compiler_errors: vec!["cannot find symbol".into()],
                test_runner_completed: true,
                failed_tests: vec!["TestA#bug".into()],
                infra_error: false,
                first_error: None,
                summary: None,
                log_url: None,
            },
        );
        assert!(!compile_err.passed);

        // Incomplete runner -> FAIL
        let incomplete = evaluate_variant(
            &v,
            &VariantReportInput {
                index: 0,
                commit_oid: String::new(),
                tree_oid: String::new(),
                compiler_errors: vec![],
                test_runner_completed: false,
                failed_tests: vec!["TestA#bug".into()],
                infra_error: false,
                first_error: None,
                summary: None,
                log_url: None,
            },
        );
        assert!(!incomplete.passed);
        // It may have ended as it should: all that is known is that no list came.
        assert_eq!(incomplete.failure_reason.as_deref(), Some("build_failed"));
    }
}
