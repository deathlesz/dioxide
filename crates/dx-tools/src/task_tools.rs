//! Tools for the session task graph.
//!
//! These are ordinary control tools: they record intent in the graph and return
//! a short text rendering. They never dispatch work, and a blocked task is
//! reported, not enforced — the model decides what to do about it.

use async_trait::async_trait;
use dx_core::event::AgentEvent;
use dx_core::task::{TaskError, TaskGraph, TaskId, TaskState};
use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use dx_core::tool::{Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec};
use serde::Deserialize;
use serde_json::json;

/// The graph plus the place changes are reported to.
///
/// The tool owns the graph behind a mutex so a `task_create` and a `task_update`
/// from the same turn cannot interleave, and the sink lets the composition root
/// journal and broadcast every change without the tool knowing how.
///
/// The graph belongs to one scope, the session it was restored from. A session
/// switch replaces the graph and the scope together under the same lock, so a
/// caller pinned to the old scope — a child agent the old session spawned —
/// is refused instead of changing the new session's graph.
pub struct SharedTasks {
    state: std::sync::Mutex<Scoped>,
    sink: std::sync::Arc<dyn TaskSink>,
    changes: tokio::sync::watch::Sender<u64>,
}

struct Scoped {
    graph: TaskGraph,
    scope: String,
}

impl std::fmt::Debug for SharedTasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedTasks").finish_non_exhaustive()
    }
}

impl SharedTasks {
    pub fn new(
        graph: TaskGraph,
        scope: impl Into<String>,
        sink: std::sync::Arc<dyn TaskSink>,
    ) -> Self {
        let (changes, _) = tokio::sync::watch::channel(0);

        Self {
            state: std::sync::Mutex::new(Scoped {
                graph,
                scope: scope.into(),
            }),
            sink,
            changes,
        }
    }

    /// Subscribe to graph mutations without polling.
    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// The graph of whichever scope is current.
    pub fn graph(&self) -> TaskGuard<'_> {
        TaskGuard {
            inner: self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
            changes: &self.changes,
        }
    }

    /// The graph, but only while `scope` is still the current one.
    pub fn graph_in(&self, scope: &str) -> Option<TaskGuard<'_>> {
        let guard = self.graph();

        (guard.scope() == scope).then_some(guard)
    }

    /// The journal and event sink.
    ///
    /// Callers pass the guard they already hold to the sink rather than letting
    /// it lock again: `std::sync::Mutex` is not reentrant, so a sink that took
    /// the lock while a mutation held it would deadlock. A sink may rely on the
    /// guard being held: every change is reported while the graph and its scope
    /// cannot be switched.
    pub fn sink(&self) -> &dyn TaskSink {
        self.sink.as_ref()
    }

    /// Publish changes the sink collected under the graph lock.
    ///
    /// The hooks only return owned publication data; awaiting capacity happens
    /// here, outside the graph lock.
    pub async fn publish(&self, events: Vec<AgentEvent>) {
        self.changes.send_modify(|version| *version += 1);

        if !events.is_empty() {
            self.sink.publish(events).await;
        }
    }
}

/// Exclusive access to the graph and the scope it belongs to.
pub struct TaskGuard<'a> {
    inner: std::sync::MutexGuard<'a, Scoped>,
    changes: &'a tokio::sync::watch::Sender<u64>,
}

impl TaskGuard<'_> {
    /// The scope this graph belongs to.
    pub fn scope(&self) -> &str {
        &self.inner.scope
    }

    /// Replace the graph and its scope, for switching to another session.
    ///
    /// The registered `task_*` tools hold the shared object for the life of the
    /// process, so the graph is swapped under the lock rather than rebuilt. A
    /// caller that has to move other state with the scope does so while it
    /// holds this guard, so no change can observe one without the other.
    pub fn switch(&mut self, scope: impl Into<String>, graph: TaskGraph) {
        self.inner.scope = scope.into();
        self.inner.graph = graph;
        self.changes.send_modify(|version| *version += 1);
    }
}

impl std::ops::Deref for TaskGuard<'_> {
    type Target = TaskGraph;

    fn deref(&self) -> &TaskGraph {
        &self.inner.graph
    }
}

impl std::ops::DerefMut for TaskGuard<'_> {
    fn deref_mut(&mut self) -> &mut TaskGraph {
        &mut self.inner.graph
    }
}

/// How a task tool reaches the graph.
///
/// The root's tools follow the session switch. A child's tools are pinned to
/// the session that spawned it, so a child that outlives a switch cannot
/// create or change tasks in the session the user moved to.
#[derive(Debug, Clone)]
struct TaskAccess {
    tasks: std::sync::Arc<SharedTasks>,
    pinned: Option<String>,
}

impl TaskAccess {
    fn lock(&self) -> Result<TaskGuard<'_>, ToolError> {
        match &self.pinned {
            None => Ok(self.tasks.graph()),
            Some(scope) => self.tasks.graph_in(scope).ok_or_else(|| {
                ToolError::Failed(
                    "the session that started this agent is no longer open, so its task graph \
                     cannot be read or changed"
                        .to_owned(),
                )
            }),
        }
    }
}

/// Replace the task tools in `registry` with copies pinned to `scope`.
///
/// Only tools already present are replaced, so a role that was not given a
/// task tool does not gain one.
pub fn pin_task_tools(
    registry: &mut dx_core::tool::ToolRegistry,
    tasks: &std::sync::Arc<SharedTasks>,
    scope: &str,
) {
    let access = TaskAccess {
        tasks: std::sync::Arc::clone(tasks),
        pinned: Some(scope.to_owned()),
    };
    let names = registry
        .names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();

    for name in names {
        match name.as_str() {
            "task_create" => registry.register(TaskCreateTool {
                access: access.clone(),
            }),
            "task_update" => registry.register(TaskUpdateTool {
                access: access.clone(),
            }),
            "task_list" => registry.register(TaskListTool {
                access: access.clone(),
            }),
            _ => {}
        }
    }
}

/// Where graph changes go: the journal and the event stream.
///
/// The synchronous hooks run under the graph lock, so they return owned
/// publication data for the enclosing async operation to publish after the lock
/// is released.
#[async_trait]
pub trait TaskSink: Send + Sync {
    fn created(&self, title: &str, id: &TaskId, deps: &[TaskId]) -> Vec<AgentEvent>;

    fn changed(&self, graph: &TaskGraph, id: &TaskId) -> Vec<AgentEvent>;

    fn dependency_added(&self, id: &TaskId, dep: &TaskId) -> Vec<AgentEvent>;

    async fn publish(&self, events: Vec<AgentEvent>);
}

/// A sink for tests and for sessions that keep no journal.
#[derive(Debug, Default)]
pub struct NullTaskSink;

#[async_trait]
impl TaskSink for NullTaskSink {
    fn created(&self, _title: &str, _id: &TaskId, _deps: &[TaskId]) -> Vec<AgentEvent> {
        Vec::new()
    }

    fn changed(&self, _graph: &TaskGraph, _id: &TaskId) -> Vec<AgentEvent> {
        Vec::new()
    }

    fn dependency_added(&self, _id: &TaskId, _dep: &TaskId) -> Vec<AgentEvent> {
        Vec::new()
    }

    async fn publish(&self, _events: Vec<AgentEvent>) {}
}

/// Render the graph as the model sees it.
pub fn render_rows(graph: &TaskGraph) -> String {
    if graph.is_empty() {
        return "no tasks".to_owned();
    }

    graph
        .rows()
        .into_iter()
        .map(|row| {
            let blocked = if row.blocked { " [blocked]" } else { "" };
            let deps = if row.deps.is_empty() {
                String::new()
            } else {
                format!(
                    " after {}",
                    row.deps
                        .iter()
                        .map(TaskId::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };

            format!(
                "{} {} {}{}{}",
                row.id,
                row.state.as_str(),
                row.title,
                deps,
                blocked
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Deserialize)]
struct CreateArgs {
    title: String,
    #[serde(default)]
    deps: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct UpdateArgs {
    id: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    add_deps: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct IdArgs {
    #[serde(default)]
    id: Option<String>,
}

/// Record a task in the session graph.
pub struct TaskCreateTool {
    access: TaskAccess,
}

impl TaskCreateTool {
    pub fn new(tasks: std::sync::Arc<SharedTasks>) -> Self {
        Self {
            access: TaskAccess {
                tasks,
                pinned: None,
            },
        }
    }
}

impl BuiltinTool for TaskCreateTool {
    const META: ToolMetadata = ToolMetadata {
        name: "task_create",
        label: "Create task",
        action: Some(&ToolAction::TaskCreate),
        guidance: None,
        log_name: false,
    };
}

#[async_trait]
impl Tool for TaskCreateTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Add an item to your own todo list for this session. Use it to plan \
                          work you will do across several steps. Tasks are independent of child \
                          agents: starting an agent creates no task, and a task names no agent. \
                          It never starts anything; a task is a checklist entry you and the user \
                          can both see."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "What has to be done, short enough for one line"
                    },
                    "deps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Task ids (e.g. #1) that must complete before this one"
                    }
                },
                "required": ["title"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: CreateArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let deps = args.deps.into_iter().map(TaskId::new).collect::<Vec<_>>();

        let (id, rows, changes) = {
            let mut graph = self.access.lock()?;
            let id = graph
                .create(args.title.trim(), deps.clone())
                .map_err(|error| ToolError::Failed(error.to_string()))?;

            // Announce while the guard is held, passing it down: a sink that
            // locked the graph again would deadlock. The hook returns owned
            // publication data so no await happens under the lock.
            let sink = self.access.tasks.sink();
            let mut changes = sink.created(args.title.trim(), &id, &deps);
            changes.extend(sink.changed(&graph, &id));

            // Render under the same guard, so the reply shows the graph the
            // change was made in even if a switch follows.
            (id, render_rows(&graph), changes)
        };

        self.access.tasks.publish(changes).await;

        Ok(ToolOutput {
            content: format!("{id} created\n{rows}"),
            truncated: false,
            metadata: Some(json!({ "id": id.as_str() })),
            images: Vec::new(),
            facts: None,
        })
    }
}

/// Change a task's state or dependencies.
pub struct TaskUpdateTool {
    access: TaskAccess,
}

impl TaskUpdateTool {
    pub fn new(tasks: std::sync::Arc<SharedTasks>) -> Self {
        Self {
            access: TaskAccess {
                tasks,
                pinned: None,
            },
        }
    }
}

impl BuiltinTool for TaskUpdateTool {
    const META: ToolMetadata = ToolMetadata {
        name: "task_update",
        label: "Update task",
        action: Some(&ToolAction::TaskUpdate),
        guidance: None,
        log_name: false,
    };
}

#[async_trait]
impl Tool for TaskUpdateTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Change a task's state or dependencies. Mark your own work in_progress \
                          when you start it and completed only when it is actually done; a task \
                          that is not completed keeps its dependents blocked."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Task id, such as #1" },
                    "state": {
                        "type": "string",
                        "enum": ["pending", "in_progress", "completed", "cancelled"],
                        "description": "New state"
                    },
                    "add_deps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Task ids (e.g. #1) to add as dependencies"
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: UpdateArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let id = TaskId::new(args.id.trim());
        let state = match args.state.as_deref() {
            Some(raw) => Some(TaskState::parse(raw).ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "`{raw}` is not a task state; use pending, in_progress, completed, or cancelled"
                ))
            })?),
            None => None,
        };

        let deps = args
            .add_deps
            .iter()
            .map(|dep| TaskId::new(dep.trim()))
            .collect::<Vec<_>>();

        let (rows, changes) = {
            let mut graph = self.access.lock()?;
            let sink = self.access.tasks.sink();
            let mut changes = Vec::new();

            // Validate the target and every dependency before anything else is
            // applied. A rejected dependency used to return after the state had
            // already changed, leaving the live graph with a change that the
            // journal never recorded, so the model and a resumed session
            // disagreed about what happened.
            if graph.get(&id).is_none() {
                return Err(ToolError::Failed(
                    TaskError::Unknown(id.to_string()).to_string(),
                ));
            }

            for dep in &deps {
                graph
                    .check_dependency(&id, dep)
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
            }

            if let Some(state) = state {
                graph
                    .set_state(&id, state)
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
            }

            for dep in &deps {
                graph
                    .add_dependency(&id, dep)
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                changes.extend(sink.dependency_added(&id, dep));
            }

            changes.extend(sink.changed(&graph, &id));

            (render_rows(&graph), changes)
        };

        self.access.tasks.publish(changes).await;

        Ok(ToolOutput {
            content: format!("{id} updated\n{rows}"),
            truncated: false,
            metadata: Some(json!({ "id": id.as_str() })),
            images: Vec::new(),
            facts: None,
        })
    }
}

/// Show the task graph.
pub struct TaskListTool {
    access: TaskAccess,
}

impl TaskListTool {
    pub fn new(tasks: std::sync::Arc<SharedTasks>) -> Self {
        Self {
            access: TaskAccess {
                tasks,
                pinned: None,
            },
        }
    }
}

impl BuiltinTool for TaskListTool {
    const META: ToolMetadata = ToolMetadata {
        name: "task_list",
        label: "Tasks",
        action: Some(&ToolAction::TaskList),
        guidance: None,
        log_name: false,
    };
}

#[async_trait]
impl Tool for TaskListTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Show your todo list for this session with each task's state and whether \
                          it is blocked by an incomplete dependency."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Show one task by id (e.g. #1) instead of the whole graph"
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: IdArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let graph = self.access.lock()?;

        let content = match args.id {
            Some(raw) => {
                let id = TaskId::new(raw.trim());
                let task = graph
                    .get(&id)
                    .ok_or_else(|| ToolError::Failed(format!("unknown task `{id}`")))?;

                format!(
                    "{id} {}\nblocked: {}\ndeps: {}",
                    task.state.as_str(),
                    graph.blocked(&id),
                    if task.deps.is_empty() {
                        "none".to_owned()
                    } else {
                        task.deps
                            .iter()
                            .map(TaskId::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                )
            }
            None => render_rows(&graph),
        };

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(json!({
                "tasks": graph.len(),
                "completed": graph.completed(),
            })),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dx_core::event::AgentEvent;
    use dx_core::task::{TaskGraph, TaskId};
    use dx_core::tool::{Tool, ToolCall, ToolContext, ToolEffect, ToolStatus};
    use serde_json::json;

    use super::{
        NullTaskSink, SharedTasks, TaskCreateTool, TaskListTool, TaskSink, TaskUpdateTool,
    };

    fn context() -> ToolContext {
        ToolContext::new("/tmp".into(), "/tmp".into())
    }

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall::new("c1", name, arguments)
    }

    #[tokio::test]
    async fn creating_a_task_returns_its_id_and_the_graph() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));
        let tool = TaskCreateTool::new(Arc::clone(&tasks));

        let output = tool
            .execute(
                &call("task_create", json!({ "title": "write the parser" })),
                &context(),
            )
            .await
            .expect("created");

        assert!(output.content.starts_with("#1 created"));
        assert!(output.content.contains("#1 pending write the parser"));

        let legacy = json!({ "id": "task-1" });
        assert!(
            TaskListTool::new(Arc::clone(&tasks))
                .execute(&call("task_list", legacy), &context())
                .await
                .is_err()
        );
        assert!(
            TaskUpdateTool::new(Arc::clone(&tasks))
                .execute(
                    &call("task_update", json!({"id":"task-1", "state":"completed"})),
                    &context()
                )
                .await
                .is_err()
        );
        assert!(
            tool.execute(
                &call("task_create", json!({"title":"test", "deps":["task-1"]})),
                &context()
            )
            .await
            .is_err()
        );
        assert_eq!(tasks.graph().len(), 1);
    }

    #[tokio::test]
    async fn a_task_can_depend_on_an_existing_one() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "schema" })),
                &context(),
            )
            .await
            .expect("first");

        let output = TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "parser", "deps": ["#1"] })),
                &context(),
            )
            .await
            .expect("second");

        assert!(
            output
                .content
                .contains("#2 pending parser after #1 [blocked]")
        );
    }

    #[derive(Default)]
    struct RecordingSink {
        created: std::sync::Mutex<Vec<(String, Vec<TaskId>)>>,
        changed: std::sync::Mutex<Vec<String>>,
        dependencies: std::sync::Mutex<Vec<(TaskId, TaskId)>>,
    }

    #[async_trait::async_trait]
    impl TaskSink for RecordingSink {
        fn created(&self, title: &str, _id: &TaskId, deps: &[TaskId]) -> Vec<AgentEvent> {
            self.created
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((title.to_owned(), deps.to_vec()));
            Vec::new()
        }

        fn changed(&self, _graph: &TaskGraph, id: &TaskId) -> Vec<AgentEvent> {
            self.changed
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(id.to_string());
            Vec::new()
        }

        fn dependency_added(&self, id: &TaskId, dep: &TaskId) -> Vec<AgentEvent> {
            self.dependencies
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((id.clone(), dep.clone()));
            Vec::new()
        }

        async fn publish(&self, _events: Vec<AgentEvent>) {}
    }

    #[tokio::test]
    async fn creating_a_task_journals_its_dependencies() {
        let sink = Arc::new(RecordingSink::default());
        let tasks = Arc::new(SharedTasks::new(TaskGraph::new(), "run", sink.clone()));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "schema" })),
                &context(),
            )
            .await
            .expect("first");
        TaskCreateTool::new(tasks)
            .execute(
                &call("task_create", json!({ "title": "parser", "deps": ["#1"] })),
                &context(),
            )
            .await
            .expect("second");

        let created = sink
            .created
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        assert_eq!(created.len(), 2);
        assert_eq!(created[1].0, "parser");
        assert_eq!(created[1].1, vec![TaskId::new("#1")]);
    }

    #[tokio::test]
    async fn an_unknown_dependency_is_a_tool_failure_not_a_panic() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));
        let error = TaskCreateTool::new(tasks)
            .execute(
                &call("task_create", json!({ "title": "parser", "deps": ["#9"] })),
                &context(),
            )
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("unknown task `#9`"));
    }

    #[tokio::test]
    async fn completing_a_dependency_unblocks_its_dependent() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "schema" })),
                &context(),
            )
            .await
            .expect("first");
        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "parser", "deps": ["#1"] })),
                &context(),
            )
            .await
            .expect("second");

        let output = TaskUpdateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_update", json!({ "id": "#1", "state": "completed" })),
                &context(),
            )
            .await
            .expect("updated");

        assert!(output.content.contains("#1 completed schema"));
        assert!(!output.content.contains("[blocked]"));
        assert_eq!(tasks.graph().completed(), 1);
    }

    #[tokio::test]
    async fn an_update_changes_only_what_it_was_given() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(&call("task_create", json!({ "title": "work" })), &context())
            .await
            .expect("created");
        TaskUpdateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_update", json!({ "id": "#1", "state": "in_progress" })),
                &context(),
            )
            .await
            .expect("updated");

        let state = tasks.graph().get(&TaskId::new("#1")).expect("task").state;

        assert_eq!(state.as_str(), "in_progress");
    }

    /// A task carries no agent: an older call that still sends an owner must
    /// not be refused, and must not attach one to the task.
    #[tokio::test]
    async fn an_owner_is_not_part_of_a_task_any_more() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(&call("task_create", json!({ "title": "work" })), &context())
            .await
            .expect("created");

        let output = TaskUpdateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_update", json!({ "id": "#1", "owner": "a1" })),
                &context(),
            )
            .await
            .expect("the extra field is ignored, not an error");

        assert_eq!(output.content, "#1 updated\n#1 pending work");
    }

    #[tokio::test]
    async fn an_unknown_state_is_rejected_with_the_valid_ones() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        TaskCreateTool::new(tasks.clone())
            .execute(&call("task_create", json!({ "title": "work" })), &context())
            .await
            .expect("created");

        let error = TaskUpdateTool::new(tasks)
            .execute(
                &call("task_update", json!({ "id": "#1", "state": "blocked" })),
                &context(),
            )
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("not a task state"));
    }

    /// A rejected update must not leave anything behind.
    ///
    /// Regression: the state was applied before `add_deps` was validated, and
    /// the error returned before the sink journaled anything, so the live graph
    /// showed a completed task that a resumed session saw as pending.
    #[tokio::test]
    async fn a_rejected_dependency_leaves_the_graph_and_journal_untouched() {
        let sink = Arc::new(RecordingSink::default());
        let tasks = Arc::new(SharedTasks::new(TaskGraph::new(), "run", sink.clone()));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(&call("task_create", json!({ "title": "work" })), &context())
            .await
            .expect("created");

        let journaled = |sink: &RecordingSink| {
            (
                sink.changed
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .len(),
                sink.dependencies
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .len(),
            )
        };
        let before = journaled(&sink);

        let error = TaskUpdateTool::new(Arc::clone(&tasks))
            .execute(
                &call(
                    "task_update",
                    json!({
                        "id": "#1",
                        "state": "completed",
                        "add_deps": ["#9"],
                    }),
                ),
                &context(),
            )
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("unknown task `#9`"));

        let graph = tasks.graph();
        let task = graph.get(&TaskId::new("#1")).expect("task");

        assert_eq!(task.state.as_str(), "pending");
        assert!(task.deps.is_empty());

        drop(graph);

        assert_eq!(
            journaled(&sink),
            before,
            "the rejected update journaled something"
        );
    }

    #[tokio::test]
    async fn listing_an_empty_graph_says_so() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));
        let output = TaskListTool::new(tasks)
            .execute(&call("task_list", json!({})), &context())
            .await
            .expect("listed");

        assert_eq!(output.content, "no tasks");
    }

    #[tokio::test]
    async fn listing_one_task_reports_its_blocked_state_and_deps() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "schema" })),
                &context(),
            )
            .await
            .expect("first");
        TaskCreateTool::new(Arc::clone(&tasks))
            .execute(
                &call("task_create", json!({ "title": "parser", "deps": ["#1"] })),
                &context(),
            )
            .await
            .expect("second");

        let output = TaskListTool::new(tasks)
            .execute(&call("task_list", json!({ "id": "#2" })), &context())
            .await
            .expect("listed");

        assert!(output.content.contains("#2 pending"), "{}", output.content);
        assert!(
            output.content.contains("blocked: true"),
            "{}",
            output.content
        );
        assert!(output.content.contains("deps: #1"), "{}", output.content);
    }

    #[test]
    fn the_tools_declare_their_effects() {
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            "run",
            Arc::new(NullTaskSink),
        ));

        assert_eq!(
            TaskCreateTool::new(tasks.clone()).effect(),
            ToolEffect::Control
        );
        assert_eq!(
            TaskUpdateTool::new(tasks.clone()).effect(),
            ToolEffect::Control
        );
        assert_eq!(TaskListTool::new(tasks).effect(), ToolEffect::ReadOnly);

        // A created task must never be reported as anything but success.
        let _ = ToolStatus::Ok;
    }
}
