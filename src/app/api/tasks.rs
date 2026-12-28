//! `task.*` and `reserve.*`: the shared task list and file reservations. The app
//! answers them so a claim is decided on the thread that also closes panes and
//! releases agents, and so the holder is read from the caller's pane instead of
//! trusted from the request.

use std::path::Path;

use super::responses::{encode_error, encode_error_details, encode_success};
use crate::api::schema::{
    ReserveCreateParams, ReserveListParams, ReserveReleaseParams, ResponseResult, TaskAddParams,
    TaskClaimParams, TaskDoneParams, TaskHolder, TaskListParams, TaskReleaseParams,
};
use crate::app::agents::{valid_agent_name, INVALID_AGENT_NAME_MESSAGE};
use crate::app::App;
use crate::tasks::{normalize_path, scope_of, Scope, TaskError};

impl App {
    /// The list a request belongs to: the repository of the caller's `cwd`
    /// (its git common directory), else that directory itself.
    fn task_scope(&self, id: &str, cwd: &str) -> Result<Scope, String> {
        if !Path::new(cwd).is_absolute() {
            return Err(encode_error(
                id.to_owned(),
                "invalid_cwd",
                format!("cwd {cwd:?} must be an absolute path"),
            ));
        }
        Ok(scope_of(Path::new(cwd)))
    }

    /// Who a request speaks as: the pane it runs in and that pane's agent name,
    /// plus the pane's terminal so its reservations can follow it. A request
    /// from outside any pane is the human, named by `agent` when it is valid;
    /// so is a command typed at a pane's prompt, the `caller_pid` the api layer
    /// kept because it verified one.
    fn task_holder(
        &self,
        id: &str,
        caller_pane_id: Option<&str>,
        caller_pid: Option<u32>,
        agent: Option<&str>,
    ) -> Result<(TaskHolder, Option<String>), String> {
        let pane = caller_pane_id
            .filter(|_| caller_pid.is_none())
            .filter(|pane_id| !pane_id.is_empty())
            .and_then(|pane_id| self.parse_current_public_pane_id(pane_id))
            .and_then(|(ws_idx, pane_id)| {
                let pane_id_public = self.public_pane_id(ws_idx, pane_id)?;
                let terminal_id = self
                    .state
                    .workspaces
                    .get(ws_idx)
                    .and_then(|ws| ws.terminal_id(pane_id))?;
                let agent = self
                    .state
                    .terminals
                    .get(terminal_id)
                    .filter(|terminal| terminal.is_agent_terminal())
                    .and_then(|terminal| terminal.agent_name.clone());
                Some((
                    TaskHolder {
                        agent,
                        pane_id: Some(pane_id_public),
                    },
                    Some(terminal_id.to_string()),
                ))
            });
        if let Some(pane) = pane {
            return Ok(pane);
        }
        if let Some(agent) = agent {
            if !valid_agent_name(agent) {
                return Err(encode_error(
                    id.to_owned(),
                    "invalid_agent_name",
                    INVALID_AGENT_NAME_MESSAGE,
                ));
            }
            return Ok((
                TaskHolder {
                    agent: Some(agent.to_owned()),
                    pane_id: None,
                },
                None,
            ));
        }
        Ok((TaskHolder::default(), None))
    }

    pub(super) fn handle_task_add(&mut self, id: String, params: TaskAddParams) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        match self.state.tasks.add(
            &scope,
            &params.title,
            params.notes.as_deref(),
            params.priority,
        ) {
            Ok(task) => encode_success(id, ResponseResult::TaskRecord { task }),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_task_list(&mut self, id: String, params: TaskListParams) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        match self.state.tasks.list(&scope, params.status) {
            Ok(tasks) => encode_success(
                id,
                ResponseResult::TaskList {
                    scope: scope.key,
                    tasks,
                },
            ),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_task_claim(&mut self, id: String, params: TaskClaimParams) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        let (holder, _) = match self.task_holder(
            &id,
            params.caller_pane_id.as_deref(),
            params.caller_pid,
            params.agent.as_deref(),
        ) {
            Ok(holder) => holder,
            Err(response) => return response,
        };
        match self.state.tasks.claim(&scope, &params.task_id, &holder) {
            Ok(task) => encode_success(id, ResponseResult::TaskRecord { task }),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_task_done(&mut self, id: String, params: TaskDoneParams) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        let (holder, _) = match self.task_holder(
            &id,
            params.caller_pane_id.as_deref(),
            params.caller_pid,
            None,
        ) {
            Ok(holder) => holder,
            Err(response) => return response,
        };
        match self
            .state
            .tasks
            .done(&scope, &params.task_id, &holder, params.summary.as_deref())
        {
            Ok(task) => encode_success(id, ResponseResult::TaskRecord { task }),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_task_release(&mut self, id: String, params: TaskReleaseParams) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        let (holder, _) = match self.task_holder(
            &id,
            params.caller_pane_id.as_deref(),
            params.caller_pid,
            None,
        ) {
            Ok(holder) => holder,
            Err(response) => return response,
        };
        match self
            .state
            .tasks
            .release_task(&scope, &params.task_id, &holder)
        {
            Ok(task) => encode_success(id, ResponseResult::TaskRecord { task }),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_reserve_create(
        &mut self,
        id: String,
        params: ReserveCreateParams,
    ) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        let (holder, terminal_id) = match self.task_holder(
            &id,
            params.caller_pane_id.as_deref(),
            params.caller_pid,
            params.agent.as_deref(),
        ) {
            Ok(holder) => holder,
            Err(response) => return response,
        };
        let paths = match normalize_paths(&params.paths, &scope) {
            Ok(paths) => paths,
            Err(error) => {
                return encode_error_details(id, error.code, &error.message, error.details)
            }
        };
        if paths.is_empty() {
            return encode_error(
                id,
                "reservation_invalid_path",
                "reserve needs at least one path",
            );
        }
        let ttl_ms = params
            .ttl_ms
            .unwrap_or_else(|| self.state.tasks.default_ttl_ms());
        match self.state.tasks.reserve(
            &scope,
            &holder,
            terminal_id.as_deref(),
            &paths,
            params.task.as_deref(),
            ttl_ms,
        ) {
            Ok(reservations) => encode_success(
                id,
                ResponseResult::ReservationsPlaced {
                    scope: scope.key,
                    reservations,
                },
            ),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_reserve_list(&mut self, id: String, params: ReserveListParams) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        match self.state.tasks.reservations(&scope) {
            Ok(reservations) => encode_success(
                id,
                ResponseResult::ReservationList {
                    scope: scope.key,
                    reservations,
                },
            ),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    pub(super) fn handle_reserve_release(
        &mut self,
        id: String,
        params: ReserveReleaseParams,
    ) -> String {
        let scope = match self.task_scope(&id, &params.cwd) {
            Ok(scope) => scope,
            Err(response) => return response,
        };
        let (holder, _) = match self.task_holder(
            &id,
            params.caller_pane_id.as_deref(),
            params.caller_pid,
            None,
        ) {
            Ok(holder) => holder,
            Err(response) => return response,
        };
        let paths = if params.all {
            None
        } else {
            match normalize_paths(&params.paths, &scope) {
                Ok(paths) if paths.is_empty() => {
                    return encode_error(
                        id,
                        "invalid_params",
                        "reserve release needs paths, or all: true for every reservation",
                    )
                }
                Ok(paths) => Some(paths),
                Err(error) => {
                    return encode_error_details(id, error.code, &error.message, error.details)
                }
            }
        };
        match self
            .state
            .tasks
            .release_reservations(&scope, &holder, paths.as_deref())
        {
            Ok(released) => encode_success(
                id,
                ResponseResult::ReservationsReleased {
                    scope: scope.key,
                    released,
                },
            ),
            Err(error) => encode_error_details(id, error.code, &error.message, error.details),
        }
    }

    /// After a restart: reservations outlive the server, so the ones whose pane
    /// did not come back end here and the rest follow their pane's new terminal.
    pub(crate) fn refresh_reservations(&self) {
        self.state.tasks.retain_live_panes(|pane_id| {
            self.parse_current_public_pane_id(pane_id)
                .and_then(|(ws_idx, pane_id)| {
                    self.state
                        .workspaces
                        .get(ws_idx)
                        .and_then(|ws| ws.terminal_id(pane_id))
                })
                .map(|terminal_id| terminal_id.to_string())
        });
    }
}

/// The request's paths, normalized and without duplicates, in request order.
fn normalize_paths(raw: &[String], scope: &Scope) -> Result<Vec<String>, TaskError> {
    let mut paths = Vec::with_capacity(raw.len());
    for raw in raw {
        let path = normalize_path(raw, scope)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::TaskStatusFilter;
    use crate::config::Config;
    use crate::tasks::TaskStore;

    fn app(name: &str) -> (App, std::path::PathBuf) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let dir =
            std::env::temp_dir().join(format!("orbix-task-api-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        app.state.tasks = TaskStore::open(dir.clone(), "default", 60_000);
        (app, dir)
    }

    fn add(cwd: &str, title: &str) -> TaskAddParams {
        TaskAddParams {
            cwd: cwd.into(),
            title: title.into(),
            notes: None,
            priority: 0,
        }
    }

    fn list(cwd: &str) -> TaskListParams {
        TaskListParams {
            cwd: cwd.into(),
            status: TaskStatusFilter::All,
            json: false,
        }
    }

    fn claim(cwd: &str, task_id: &str, agent: Option<&str>) -> TaskClaimParams {
        TaskClaimParams {
            cwd: cwd.into(),
            task_id: task_id.into(),
            agent: agent.map(str::to_owned),
            caller_pane_id: None,
            caller_pid: None,
        }
    }

    fn done(cwd: &str, task_id: &str, summary: Option<&str>) -> TaskDoneParams {
        TaskDoneParams {
            cwd: cwd.into(),
            task_id: task_id.into(),
            summary: summary.map(str::to_owned),
            caller_pane_id: None,
            caller_pid: None,
        }
    }

    fn reserve(cwd: &str, paths: &[&str]) -> ReserveCreateParams {
        ReserveCreateParams {
            cwd: cwd.into(),
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            agent: None,
            task: None,
            ttl_ms: None,
            caller_pane_id: None,
            caller_pid: None,
            json: false,
        }
    }

    fn result(response: &str) -> serde_json::Value {
        serde_json::from_str(response).expect("a response envelope")
    }

    #[test]
    fn task_requests_need_an_absolute_cwd_and_a_valid_agent_name() {
        let (mut app, dir) = app("validation");
        let relative = result(&app.handle_task_add("a".into(), add("relative/dir", "Fix")));
        assert_eq!(relative["error"]["code"], "invalid_cwd");
        let listed = result(&app.handle_task_list("a".into(), list("relative")));
        assert_eq!(listed["error"]["code"], "invalid_cwd");
        let bad_agent =
            result(&app.handle_task_claim("a".into(), claim("/repo", "t1", Some("Bad Name"))));
        assert_eq!(bad_agent["error"]["code"], "invalid_agent_name");
        assert_eq!(bad_agent["error"]["message"], INVALID_AGENT_NAME_MESSAGE);
        let reserve = result(&app.handle_reserve_create("a".into(), reserve("repo", &["x"])));
        assert_eq!(reserve["error"]["code"], "invalid_cwd");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_human_outside_a_pane_adds_lists_claims_finishes_and_releases() {
        let (mut app, dir) = app("human");
        let cwd = dir.to_string_lossy().into_owned();
        let added = result(&app.handle_task_add("a".into(), add(&cwd, "Fix login")));
        assert_eq!(added["result"]["type"], "task_record");
        assert_eq!(added["result"]["task"]["id"], "t1");
        assert_eq!(added["result"]["task"]["status"], "open");
        app.handle_task_add("a".into(), add(&cwd, "Add tests"));
        let listed = result(&app.handle_task_list("a".into(), list(&cwd)));
        assert_eq!(listed["result"]["type"], "task_list");
        assert_eq!(listed["result"]["scope"], dir.to_string_lossy().as_ref());
        assert_eq!(listed["result"]["tasks"].as_array().unwrap().len(), 2);
        let claimed = result(&app.handle_task_claim("a".into(), claim(&cwd, "t1", Some("lead"))));
        assert_eq!(claimed["result"]["task"]["status"], "claimed");
        assert_eq!(claimed["result"]["task"]["claimed_by"]["agent"], "lead");
        // The human may also claim without a name: the holder is `user`.
        let unnamed = result(&app.handle_task_claim("a".into(), claim(&cwd, "t2", None)));
        assert_eq!(
            unnamed["result"]["task"]["claimed_by"],
            serde_json::json!({})
        );
        let finished = result(&app.handle_task_done("a".into(), done(&cwd, "t1", Some("Fixed"))));
        assert_eq!(finished["result"]["task"]["status"], "done");
        assert_eq!(finished["result"]["task"]["summary"], "Fixed");
        let refused = result(&app.handle_task_claim("a".into(), claim(&cwd, "t1", Some("other"))));
        assert_eq!(refused["error"]["code"], "task_already_done");
        let missing = result(&app.handle_task_release(
            "a".into(),
            TaskReleaseParams {
                cwd: cwd.clone(),
                task_id: "t9".into(),
                caller_pane_id: None,
                caller_pid: None,
            },
        ));
        assert_eq!(missing["error"]["code"], "task_not_found");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reservations_report_conflicts_with_the_holder_and_normalize_paths() {
        let (mut app, dir) = app("reservations");
        let cwd = dir.to_string_lossy().into_owned();
        let mut first = reserve(&cwd, &["src/", "./docs"]);
        first.agent = Some("worker-a".into());
        let placed = result(&app.handle_reserve_create("a".into(), first));
        assert_eq!(placed["result"]["type"], "reservations_placed");
        assert_eq!(
            placed["result"]["reservations"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["path"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["src", "docs"],
            "every requested path, in request order"
        );
        assert_eq!(placed["result"]["reservations"][1]["holder"], "worker-a");
        assert!(
            placed["result"]["reservations"][1]["expires_at"].is_u64(),
            "the default ttl applies"
        );
        let mut second = reserve(&cwd, &["LICENSE", "src/api.rs"]);
        second.agent = Some("worker-b".into());
        let conflict = result(&app.handle_reserve_create("a".into(), second));
        assert_eq!(conflict["error"]["code"], "reservation_conflict");
        assert_eq!(conflict["error"]["conflicts"][0]["path"], "src");
        assert_eq!(conflict["error"]["conflicts"][0]["holder"], "worker-a");
        let listed = result(&app.handle_reserve_list(
            "a".into(),
            ReserveListParams {
                cwd: cwd.clone(),
                json: false,
            },
        ));
        assert_eq!(
            listed["result"]["reservations"].as_array().unwrap().len(),
            2,
            "nothing else was reserved"
        );
        let outside =
            result(&app.handle_reserve_create("a".into(), reserve(&cwd, &["../elsewhere"])));
        assert_eq!(outside["error"]["code"], "path_outside_repo");
        let absolute = format!("{cwd}/README.md");
        let inside =
            result(&app.handle_reserve_create("a".into(), reserve(&cwd, &[absolute.as_str()])));
        assert_eq!(
            inside["result"]["reservations"][0]["path"], "README.md",
            "an absolute path inside the scope is made relative"
        );
        let empty = result(&app.handle_reserve_create("a".into(), reserve(&cwd, &[])));
        assert_eq!(empty["error"]["code"], "reservation_invalid_path");
        let nothing = result(&app.handle_reserve_release(
            "a".into(),
            ReserveReleaseParams {
                cwd: cwd.clone(),
                paths: Vec::new(),
                all: false,
                caller_pane_id: None,
                caller_pid: None,
                json: false,
            },
        ));
        assert_eq!(nothing["error"]["code"], "invalid_params");
        // The human outside a pane releases anyone's reservations.
        let released = result(&app.handle_reserve_release(
            "a".into(),
            ReserveReleaseParams {
                cwd: cwd.clone(),
                paths: vec!["src/api.rs".into(), "README.md".into()],
                all: false,
                caller_pane_id: None,
                caller_pid: None,
                json: false,
            },
        ));
        assert_eq!(released["result"]["type"], "reservations_released");
        assert_eq!(
            released["result"]["released"].as_array().unwrap().len(),
            1,
            "a path under src is not src itself"
        );
        let all = result(&app.handle_reserve_release(
            "a".into(),
            ReserveReleaseParams {
                cwd: cwd.clone(),
                paths: Vec::new(),
                all: true,
                caller_pane_id: None,
                caller_pid: None,
                json: false,
            },
        ));
        assert_eq!(all["result"]["released"].as_array().unwrap().len(), 2);
        assert!(app
            .state
            .tasks
            .reservations(&scope_of(&dir))
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stale_caller_pane_is_the_human() {
        let (mut app, dir) = app("stale-pane");
        let cwd = dir.to_string_lossy().into_owned();
        app.handle_task_add("a".into(), add(&cwd, "Fix login"));
        let mut request = claim(&cwd, "t1", None);
        request.caller_pane_id = Some("w9-9".into());
        let claimed = result(&app.handle_task_claim("a".into(), request));
        assert_eq!(claimed["result"]["task"]["status"], "claimed");
        assert_eq!(
            claimed["result"]["task"]["claimed_by"],
            serde_json::json!({}),
            "a pane that does not exist names nobody"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
