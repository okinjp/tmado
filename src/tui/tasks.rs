use crate::core::{
    config::{DuplicateConfig, TaskConfig},
    duplicate::SmartMarkCriterion,
    ssh::SshConnectionSpec,
    BackendOperationKind, DeleteTarget, FileOperationArgs, FileRef, ProgressUpdate, StorageBackend,
    StorageLocation, TaskData,
};
use chrono::{DateTime, Local};
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

pub type TaskId = u64;
pub type TabId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskKind {
    DuplicateSearch {
        root: PathBuf,
        options: DuplicateConfig,
    },
    KeywordSearch {
        root: PathBuf,
        query: String,
    },
    DeleteFiles {
        targets: Vec<DeleteTarget>,
        verify_hash: bool,
    },
    SmartMark {
        groups: Vec<Vec<FileRef>>,
        criterion: SmartMarkCriterion,
    },
    Terminal {
        path: PathBuf,
        command: String,
    },
    Action {
        path: PathBuf,
        name: String,
        command: String,
    },
    BulkAction {
        name: String,
        commands: Vec<String>,
    },
    FileOperation {
        operation: BackendOperationKind,
        sources: Vec<PathBuf>,
        destination: Option<PathBuf>,
        args: FileOperationArgs,
        privileged: bool,
        pty_path: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskClass {
    Scan,
    Terminal,
}

impl TaskKind {
    pub fn class(&self) -> TaskClass {
        match self {
            TaskKind::DuplicateSearch { .. } | TaskKind::KeywordSearch { .. } => TaskClass::Scan,
            TaskKind::DeleteFiles { .. } | TaskKind::SmartMark { .. } => TaskClass::Scan,
            TaskKind::Terminal { .. } | TaskKind::Action { .. } => TaskClass::Terminal,
            TaskKind::BulkAction { .. } => TaskClass::Scan,
            TaskKind::FileOperation { privileged, .. } => {
                if *privileged {
                    TaskClass::Terminal
                } else {
                    TaskClass::Scan
                }
            }
        }
    }

    pub fn terminal_path(&self) -> Option<&PathBuf> {
        match self {
            TaskKind::Terminal { path, .. } | TaskKind::Action { path, .. } => Some(path),
            TaskKind::FileOperation { pty_path, .. } => pty_path.as_ref(),
            _ => None,
        }
    }

    pub fn is_interactive_terminal(&self) -> bool {
        matches!(
            self,
            TaskKind::Terminal { .. }
                | TaskKind::Action { .. }
                | TaskKind::FileOperation {
                    privileged: true,
                    ..
                }
        )
    }

    pub fn dedupe_key(&self) -> Option<String> {
        match self {
            TaskKind::DuplicateSearch { root, options } => {
                Some(format!("dup:{}:{:?}", root.display(), options))
            }
            TaskKind::KeywordSearch { root, query } => {
                Some(format!("search:{}:{}", root.display(), query))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Running,
    Cancelling,
    Finished,
    Cancelled,
    Failed(String),
}

impl TaskStatus {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            TaskStatus::Queued | TaskStatus::Running | TaskStatus::Cancelling
        )
    }

    pub fn occupies_slot(&self) -> bool {
        matches!(self, TaskStatus::Running | TaskStatus::Cancelling)
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TaskStatus::Finished | TaskStatus::Cancelled | TaskStatus::Failed(_)
        )
    }

    pub fn label(&self) -> &str {
        match self {
            TaskStatus::Queued => "QUEUED",
            TaskStatus::Running => "RUNNING",
            TaskStatus::Cancelling => "CANCELLING",
            TaskStatus::Finished => "FINISHED",
            TaskStatus::Cancelled => "CANCELLED",
            TaskStatus::Failed(_) => "FAILED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFailure {
    pub summary: String,
    pub detail: Option<String>,
}

impl TaskFailure {
    pub fn from_message(message: impl Into<String>) -> Self {
        Self {
            summary: message.into(),
            detail: None,
        }
    }

    pub fn new(summary: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            summary: summary.into(),
            detail,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskProgress {
    pub phase: String,
    pub current: u64,
    pub total: u64,
    pub message: String,
}

#[derive(Clone, Debug)]
pub enum TaskUpdate {
    Progress(TaskProgress),
    Finished {
        message: String,
        data: Option<TaskData>,
    },
    Cancelled {
        data: Option<TaskData>,
    },
    Failed {
        failure: TaskFailure,
        data: Option<TaskData>,
    },
}

#[derive(Clone, Debug)]
pub struct TaskEvent {
    pub task_id: TaskId,
    pub update: TaskUpdate,
}

#[derive(Clone)]
pub struct TaskOriginContext {
    pub backend: Arc<dyn StorageBackend>,
    pub backend_instance_id: u64,
    pub current_dir: PathBuf,
    pub start_dir: PathBuf,
    pub ssh_connection: Option<SshConnectionSpec>,
    pub ssh_home: Option<PathBuf>,
    pub backend_label: String,
}

pub struct TaskRecord {
    pub id: TaskId,
    pub kind: TaskKind,
    pub description: String,
    pub cwd: PathBuf,
    pub origin_tab: Option<TabId>,
    pub origin_location: Option<StorageLocation>,
    pub origin_context: Option<TaskOriginContext>,
    pub status: TaskStatus,
    pub progress: Option<TaskProgress>,
    pub result: Option<TaskData>,
    pub result_message: Option<String>,
    pub failure: Option<TaskFailure>,
    pub timestamp: DateTime<Local>,
    pub finished_at: Option<DateTime<Local>>,
    pub cancel_token: Option<CancellationToken>,
}

pub struct PendingTerminal {
    pub id: TaskId,
    pub backend_instance_id: u64,
    pub target_path: PathBuf,
    pub command: String,
    pub local_cwd: PathBuf,
    pub rows: u16,
    pub cols: u16,
}

pub struct TaskManager {
    next_id: TaskId,
    records: Vec<TaskRecord>,
    event_tx: UnboundedSender<TaskEvent>,
    event_rx: UnboundedReceiver<TaskEvent>,
    max_concurrent: usize,
    max_terminals: usize,
    history_limit: usize,
    deduplicate: bool,
    pub scan_queue: VecDeque<TaskId>,
    pub terminal_queue: VecDeque<PendingTerminal>,
}

impl TaskManager {
    pub fn new(config: &TaskConfig) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            next_id: 1,
            records: Vec::new(),
            event_tx,
            event_rx,
            max_concurrent: config.max_concurrent,
            max_terminals: config.max_terminals,
            history_limit: config.history_limit,
            deduplicate: config.deduplicate,
            scan_queue: VecDeque::new(),
            terminal_queue: VecDeque::new(),
        }
    }

    pub fn sender(&self) -> UnboundedSender<TaskEvent> {
        self.event_tx.clone()
    }

    pub fn tasks(&self) -> &[TaskRecord] {
        &self.records
    }

    pub fn get(&self, id: TaskId) -> Option<&TaskRecord> {
        self.records.iter().find(|t| t.id == id)
    }

    pub fn get_mut(&mut self, id: TaskId) -> Option<&mut TaskRecord> {
        self.records.iter_mut().find(|t| t.id == id)
    }

    pub fn cancel_token(&self, id: TaskId) -> Option<CancellationToken> {
        self.get(id).and_then(|t| t.cancel_token.clone())
    }

    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent.max(1)
    }

    pub fn max_terminals(&self) -> usize {
        self.max_terminals.max(1)
    }

    pub fn add_task(
        &mut self,
        kind: TaskKind,
        description: String,
        cwd: PathBuf,
    ) -> (TaskId, CancellationToken) {
        let id = self.next_id;
        self.next_id += 1;
        let token = CancellationToken::new();
        self.records.push(TaskRecord {
            id,
            kind,
            description,
            cwd,
            origin_tab: None,
            origin_location: None,
            origin_context: None,
            status: TaskStatus::Queued,
            progress: None,
            result: None,
            result_message: None,
            failure: None,
            timestamp: Local::now(),
            finished_at: None,
            cancel_token: Some(token.clone()),
        });
        (id, token)
    }

    pub fn find_active_duplicate(&self, kind: &TaskKind) -> Option<TaskId> {
        if !self.deduplicate {
            return None;
        }
        let key = kind.dedupe_key()?;
        self.records
            .iter()
            .find(|t| t.status.is_active() && t.kind.dedupe_key().as_deref() == Some(key.as_str()))
            .map(|t| t.id)
    }

    pub fn active_count(&self, class: TaskClass) -> usize {
        self.records
            .iter()
            .filter(|t| t.kind.class() == class && t.status.occupies_slot())
            .count()
    }

    pub fn running_count(&self) -> usize {
        self.records
            .iter()
            .filter(|t| t.status.occupies_slot())
            .count()
    }

    pub fn queued_count(&self) -> usize {
        self.records
            .iter()
            .filter(|t| t.status == TaskStatus::Queued)
            .count()
    }

    pub fn latest_active(&self) -> Option<&TaskRecord> {
        self.records.iter().rev().find(|t| t.status.is_active())
    }

    pub fn mark_running(&mut self, id: TaskId) {
        if let Some(task) = self.get_mut(id) {
            if task.status == TaskStatus::Queued {
                task.status = TaskStatus::Running;
            }
        }
    }

    pub fn mark_cancelling(&mut self, id: TaskId) {
        if let Some(task) = self.get_mut(id) {
            if task.status == TaskStatus::Running {
                if let Some(token) = &task.cancel_token {
                    token.cancel();
                }
                task.status = TaskStatus::Cancelling;
            }
        }
    }

    pub fn mark_cancelled(&mut self, id: TaskId) {
        if let Some(task) = self.get_mut(id) {
            if task.status.is_active() {
                task.status = TaskStatus::Cancelled;
                task.progress = None;
                task.cancel_token = None;
                task.finished_at = Some(Local::now());
            }
        }
        self.trim_history();
    }

    pub fn apply_event(&mut self, event: TaskEvent) -> bool {
        let mut changed = false;
        if let Some(task) = self.get_mut(event.task_id) {
            if task.status.is_active() {
                match event.update {
                    TaskUpdate::Progress(progress) => {
                        if task.status == TaskStatus::Running {
                            task.progress = Some(progress);
                            changed = true;
                        }
                    }
                    TaskUpdate::Finished { message, data } => {
                        task.status = TaskStatus::Finished;
                        task.result = data;
                        task.result_message = Some(message);
                        task.failure = None;
                        task.progress = None;
                        task.cancel_token = None;
                        task.finished_at = Some(Local::now());
                        changed = true;
                    }
                    TaskUpdate::Cancelled { data } => {
                        task.status = TaskStatus::Cancelled;
                        task.result = data;
                        task.failure = None;
                        task.progress = None;
                        task.cancel_token = None;
                        task.finished_at = Some(Local::now());
                        changed = true;
                    }
                    TaskUpdate::Failed { failure, data } => {
                        task.status = TaskStatus::Failed(failure.summary.clone());
                        task.result = data;
                        task.failure = Some(failure);
                        task.progress = None;
                        task.cancel_token = None;
                        task.finished_at = Some(Local::now());
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.trim_history();
        }
        changed
    }

    pub fn process_events(&mut self) -> Vec<TaskEvent> {
        let mut processed = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            if self.apply_event(event.clone()) {
                processed.push(event);
            }
        }
        processed
    }

    fn trim_history(&mut self) {
        let terminal_count = self
            .records
            .iter()
            .filter(|t| t.status.is_terminal())
            .count();
        if terminal_count <= self.history_limit {
            return;
        }
        let mut to_remove = terminal_count - self.history_limit;
        self.records.retain(|t| {
            if t.status.is_terminal() && to_remove > 0 {
                to_remove -= 1;
                false
            } else {
                true
            }
        });
    }
}

pub fn spawn_core_task<F, Fut>(
    task_id: TaskId,
    token: CancellationToken,
    event_tx: UnboundedSender<TaskEvent>,
    make_future: F,
) where
    F: FnOnce(UnboundedSender<ProgressUpdate>, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<TaskData>> + Send + 'static,
{
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<ProgressUpdate>();
    let forward_tx = event_tx.clone();
    let forward_handle = tokio::spawn(async move {
        while let Some(update) = progress_rx.recv().await {
            let progress = match update {
                ProgressUpdate::Started(message) => TaskProgress {
                    phase: message.clone(),
                    current: 0,
                    total: 0,
                    message,
                },
                ProgressUpdate::Running {
                    current,
                    total,
                    message,
                } => TaskProgress {
                    phase: message.clone(),
                    current,
                    total,
                    message,
                },
            };
            let _ = forward_tx.send(TaskEvent {
                task_id,
                update: TaskUpdate::Progress(progress),
            });
        }
    });

    let work_token = token.clone();
    tokio::spawn(async move {
        let result = make_future(progress_tx, work_token).await;
        let _ = forward_handle.await;

        let update = match result {
            Ok(data) if token.is_cancelled() => TaskUpdate::Cancelled { data: Some(data) },
            Ok(data) => {
                let message = match &data {
                    TaskData::Duplicates(groups) => {
                        format!("Found {} duplicate groups", groups.len())
                    }
                    TaskData::Search(matches) => format!("Found {} matches", matches.len()),
                    TaskData::FileOperation {
                        operation,
                        completed,
                        skipped,
                        errors,
                    } => {
                        if errors.is_empty() && skipped.is_empty() {
                            format!(
                                "{} completed ({} item(s))",
                                operation.as_str(),
                                completed.len()
                            )
                        } else {
                            format!(
                                "{} completed: {} ok, {} skipped, {} failed",
                                operation.as_str(),
                                completed.len(),
                                skipped.len(),
                                errors.len()
                            )
                        }
                    }
                    TaskData::Deleted { deleted, errors } => {
                        if errors.is_empty() {
                            format!("Deleted {} file(s)", deleted.len())
                        } else {
                            format!("Deleted {} file(s), {} failed", deleted.len(), errors.len())
                        }
                    }
                    TaskData::SmartMark { marks, .. } => {
                        format!("Marked {} file(s)", marks.len())
                    }
                };
                TaskUpdate::Finished {
                    message,
                    data: Some(data),
                }
            }
            Err(_) if token.is_cancelled() => TaskUpdate::Cancelled { data: None },
            Err(error) => TaskUpdate::Failed {
                failure: TaskFailure::from_message(format!("{:#}", error)),
                data: None,
            },
        };
        let _ = event_tx.send(TaskEvent { task_id, update });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager() -> TaskManager {
        let config = TaskConfig {
            max_concurrent: 2,
            max_terminals: 4,
            history_limit: 100,
            deduplicate: true,
        };
        TaskManager::new(&config)
    }

    #[test]
    fn test_task_ids_are_unique_and_monotonic() {
        let mut mgr = manager();
        let (id1, _) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: PathBuf::from("/a"),
                options: Default::default(),
            },
            "dup a".into(),
            PathBuf::from("/a"),
        );
        let (id2, _) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: PathBuf::from("/b"),
                options: Default::default(),
            },
            "dup b".into(),
            PathBuf::from("/b"),
        );
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
    }

    #[test]
    fn test_out_of_order_events_update_correct_tasks() {
        let mut mgr = manager();
        let (id1, _) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: PathBuf::from("/a"),
                options: Default::default(),
            },
            "task1".into(),
            PathBuf::from("/a"),
        );
        let (id2, _) = mgr.add_task(
            TaskKind::KeywordSearch {
                root: PathBuf::from("/a"),
                query: "needle".into(),
            },
            "task2".into(),
            PathBuf::from("/a"),
        );
        mgr.mark_running(id1);
        mgr.mark_running(id2);

        mgr.apply_event(TaskEvent {
            task_id: id2,
            update: TaskUpdate::Finished {
                message: "found 1".into(),
                data: Some(TaskData::Search(vec![PathBuf::from("/a/x")])),
            },
        });
        mgr.apply_event(TaskEvent {
            task_id: id1,
            update: TaskUpdate::Failed {
                failure: TaskFailure::from_message("boom"),
                data: None,
            },
        });

        assert_eq!(
            mgr.get(id1).unwrap().status,
            TaskStatus::Failed("boom".into())
        );
        assert_eq!(mgr.get(id2).unwrap().status, TaskStatus::Finished);
        assert!(matches!(
            mgr.get(id2).unwrap().result,
            Some(TaskData::Search(_))
        ));
    }

    #[test]
    fn test_cancel_is_per_task() {
        let mut mgr = manager();
        let (id1, token1) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: PathBuf::from("/a"),
                options: Default::default(),
            },
            "task1".into(),
            PathBuf::from("/a"),
        );
        let (id2, token2) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: PathBuf::from("/b"),
                options: Default::default(),
            },
            "task2".into(),
            PathBuf::from("/b"),
        );
        mgr.mark_running(id1);
        mgr.mark_running(id2);

        mgr.mark_cancelling(id1);
        assert!(token1.is_cancelled());
        assert!(!token2.is_cancelled());
        assert_eq!(mgr.get(id1).unwrap().status, TaskStatus::Cancelling);
        assert_eq!(mgr.get(id2).unwrap().status, TaskStatus::Running);

        mgr.apply_event(TaskEvent {
            task_id: id1,
            update: TaskUpdate::Cancelled { data: None },
        });
        assert_eq!(mgr.get(id1).unwrap().status, TaskStatus::Cancelled);
        assert_eq!(mgr.get(id2).unwrap().status, TaskStatus::Running);
    }

    #[test]
    fn test_duplicate_active_scan_is_detected() {
        let mut mgr = manager();
        let kind = TaskKind::KeywordSearch {
            root: PathBuf::from("/a"),
            query: "x".into(),
        };
        let (id, _) = mgr.add_task(kind.clone(), "search".into(), PathBuf::from("/a"));
        assert_eq!(mgr.find_active_duplicate(&kind), Some(id));
        mgr.apply_event(TaskEvent {
            task_id: id,
            update: TaskUpdate::Cancelled { data: None },
        });
        assert_eq!(mgr.find_active_duplicate(&kind), None);
    }

    #[test]
    fn test_history_limit_removes_oldest_finished_tasks() {
        let config = TaskConfig {
            max_concurrent: 2,
            max_terminals: 4,
            history_limit: 2,
            deduplicate: true,
        };
        let mut mgr = TaskManager::new(&config);
        for i in 0..4 {
            let kind = TaskKind::DuplicateSearch {
                root: PathBuf::from(format!("/{}", i)),
                options: Default::default(),
            };
            let (id, _) = mgr.add_task(kind, format!("task{}", i), PathBuf::from("/"));
            mgr.mark_running(id);
            mgr.apply_event(TaskEvent {
                task_id: id,
                update: TaskUpdate::Finished {
                    message: "done".into(),
                    data: None,
                },
            });
        }
        assert_eq!(mgr.tasks().len(), 2);
        assert_eq!(mgr.tasks()[0].description, "task2");
        assert_eq!(mgr.tasks()[1].description, "task3");
    }

    #[test]
    fn task_origin_backend_is_released_with_history() {
        let config = TaskConfig {
            history_limit: 0,
            ..TaskConfig::default()
        };
        let mut mgr = TaskManager::new(&config);
        let backend: Arc<dyn StorageBackend> = Arc::new(crate::core::local::LocalBackend);
        let weak = Arc::downgrade(&backend);
        let (id, _) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: "/".into(),
                options: Default::default(),
            },
            "scan".into(),
            "/".into(),
        );
        mgr.get_mut(id).unwrap().origin_context = Some(TaskOriginContext {
            backend,
            backend_instance_id: 1,
            current_dir: "/".into(),
            start_dir: "/".into(),
            ssh_connection: None,
            ssh_home: None,
            backend_label: "local".into(),
        });
        assert!(weak.upgrade().is_some());
        mgr.mark_running(id);
        mgr.apply_event(TaskEvent {
            task_id: id,
            update: TaskUpdate::Finished {
                message: "done".into(),
                data: None,
            },
        });
        assert!(mgr.get(id).is_none());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn test_ignore_late_progress_after_cancel() {
        let mut mgr = manager();
        let (id, _) = mgr.add_task(
            TaskKind::DuplicateSearch {
                root: PathBuf::from("/a"),
                options: Default::default(),
            },
            "task".into(),
            PathBuf::from("/a"),
        );
        mgr.mark_running(id);
        mgr.mark_cancelling(id);
        mgr.apply_event(TaskEvent {
            task_id: id,
            update: TaskUpdate::Progress(TaskProgress {
                phase: "p".into(),
                current: 1,
                total: 2,
                message: "m".into(),
            }),
        });
        assert_eq!(mgr.get(id).unwrap().status, TaskStatus::Cancelling);
        assert!(mgr.get(id).unwrap().progress.is_none());
    }
}
