use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cached,
    Skipped,
    Blocked,
    Cancelled,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, JobState::Pending | JobState::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IterationMetadata {
    pub iteration: usize,
    pub success: bool,
    pub status_code: Option<i32>,
    pub command_output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetMetadata {
    #[serde(rename = "CMD")]
    pub cmd: String,
    #[serde(rename = "RUNDIR")]
    pub rundir: String,
    #[serde(rename = "DEPS")]
    pub deps: String,
    #[serde(rename = "INPUTS")]
    pub inputs: String,
    #[serde(rename = "OUTPUTS")]
    pub outputs: String,
    #[serde(rename = "REPEAT")]
    pub repeat: usize,
    #[serde(rename = "FAIL_FAST")]
    pub fail_fast: bool,
    #[serde(rename = "IF")]
    pub if_expr: String,
    #[serde(rename = "CACHE")]
    pub cache: bool,
    #[serde(flatten)]
    pub extra_fields: BTreeMap<String, String>,
    pub success_count: usize,
    pub fail_count: usize,
    pub skip_count: usize,
    pub cache_count: usize,
    pub success: bool,
    pub status_code: Option<i32>,
    pub command_output: String,
    pub iterations: Vec<IterationMetadata>,
    pub unstarted_iterations: usize,
    pub state: JobState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEntry {
    pub job_num: usize,
    pub iteration: usize,
    pub total_iterations: usize,
    pub label: String,
    pub target: Option<String>,
    pub slug: String,
    pub cmd_raw: String,
    pub cmd_display: String,
    pub log_path: PathBuf,
    pub agg_log_path: PathBuf,
    pub state: JobState,
    pub exit_code: Option<i32>,
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobsFile {
    pub session_id: String,
    pub session_name: String,
    pub invoking_cmd: String,
    pub execution_mode: String,
    pub cwd: PathBuf,
    pub log_dir: PathBuf,
    pub coordinator_pid: u32,
    pub coordinator_start_time: Option<u64>,
    pub terminal_key: String,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub status: String,
    pub jobs: Vec<JobEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultsFile {
    pub session_id: String,
    pub invoking_cmd: String,
    pub execution_mode: String,
    pub status: String,
    pub exit_code: i32,
    pub total_jobs: usize,
    pub ran_jobs: usize,
    pub success_count: usize,
    pub error_count: usize,
    pub skip_count: usize,
    pub cached_count: usize,
    pub cancelled_count: usize,
    pub blocked_count: usize,
    pub wall_time_ms: u64,
    pub log_dir: PathBuf,
    pub coordinator_pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRegistryEntry {
    pub session_id: String,
    pub session_name: String,
    pub log_dir: PathBuf,
    pub jobs_json: PathBuf,
    pub results_json: PathBuf,
    pub cwd: PathBuf,
    pub invoking_cmd: String,
    pub coordinator_pid: u32,
    pub coordinator_start_time: Option<u64>,
    pub started_at_ms: u64,
    pub dismissed: bool,
}
