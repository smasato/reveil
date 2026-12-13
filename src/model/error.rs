use serde::{Deserialize, Serialize};

/// Stable names for decisions a caller can make without parsing the message.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArguments,
    DaemonUnavailable,
    DaemonRejected,
    TaskNotFound,
    RunNotFound,
    TaskLocked,
    ConfigInvalid,
    ResourceExhausted,
    StateChanged,
    DispatchSuspended,
    BackendUncertain,
    WaitTimeout,
    CommandFailed,
}

#[derive(Debug, thiserror::Error, Serialize)]
#[error("{message}")]
pub(crate) struct CommandError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocking_run_id: Option<String>,
    retryable: bool,
}

impl CommandError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            blocking_run_id: None,
            retryable: matches!(
                code,
                ErrorCode::ResourceExhausted | ErrorCode::BackendUncertain | ErrorCode::WaitTimeout
            ),
        }
    }

    pub fn task_not_found(id: &str) -> Self {
        Self::new(ErrorCode::TaskNotFound, format!("unknown task {id}"))
    }

    pub fn run_not_found(id: &str) -> Self {
        Self::new(ErrorCode::RunNotFound, format!("unknown run {id}"))
    }

    pub fn locked(blocker: &super::RunRecord) -> Self {
        let mut error = Self::new(
            ErrorCode::TaskLocked,
            format!(
                "task {} is locked by run {} ({:?}); inspect or explicitly clear it",
                blocker.task_id, blocker.id, blocker.status
            ),
        );
        error.blocking_run_id = Some(blocker.id.clone());
        error
    }

    pub fn from_report(report: eyre::Report, fallback: ErrorCode) -> Self {
        let cause = report.downcast_ref::<Self>();
        let mut error = Self::new(cause.map_or(fallback, |e| e.code), format!("{report:#}"));
        error.blocking_run_id = cause.and_then(|e| e.blocking_run_id.clone());
        error
    }
}
