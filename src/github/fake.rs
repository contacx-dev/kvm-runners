//! A small GitHub for tests: it keeps runners and does with them what GitHub
//! does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub struct FakeGithub(Arc<Mutex<Data>>);

#[derive(Default)]
struct Data {
    url: String,
    last_id: u64,
    runners: BTreeMap<u64, FakeRunner>,
    down: bool,
    /// Runners whose names start with this come online at once.
    online_prefix: Option<String>,
    /// The tags of upstream's releases, newest first.
    releases: Vec<String>,
    runs: Vec<FakeRun>,
    /// How workflow runs end. They never do without it.
    conclusion: Option<String>,
}

/// A run of the canary workflow.
#[derive(Clone)]
pub struct FakeRun {
    pub workflow: String,
    pub runner_label: String,
    pub cancelled: bool,
}

struct FakeRunner {
    name: String,
    labels: Vec<Value>,
    online: bool,
    busy: bool,
}

type Answer = (StatusCode, Json<Value>);

impl FakeGithub {
    pub async fn start() -> Self {
        let github = Self::default();
        let runners = "/orgs/{org}/actions/runners";
        let app = Router::new()
            .route(runners, get(list))
            .route(&format!("{runners}/generate-jitconfig"), post(create))
            .route(&format!("{runners}/{{id}}"), get(read).delete(delete))
            .route("/repos/{owner}/{repo}/releases", get(releases))
            .route(
                "/repos/{owner}/{repo}/actions/workflows/{workflow}/dispatches",
                post(dispatch),
            )
            .route("/repos/{owner}/{repo}/actions/runs/{id}", get(run))
            .route(
                "/repos/{owner}/{repo}/actions/runs/{id}/cancel",
                post(cancel_run),
            )
            .with_state(github.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        github.data().url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        github
    }

    pub fn url(&self) -> String {
        self.data().url.clone()
    }

    fn data(&self) -> MutexGuard<'_, Data> {
        self.0.lock().unwrap()
    }

    /// Every request fails, in a way that isn't tried again.
    pub fn set_down(&self, down: bool) {
        self.data().down = down;
    }

    fn change(&self, name: &str, change: impl FnOnce(&mut FakeRunner)) {
        let mut data = self.data();
        let runner = data.runners.values_mut().find(|r| r.name == name);
        change(runner.expect("there is no such runner"));
    }

    pub fn set_online(&self, name: &str) {
        self.change(name, |runner| runner.online = true);
    }

    pub fn start_job(&self, name: &str) {
        self.change(name, |runner| {
            runner.online = true;
            runner.busy = true;
        });
    }

    /// GitHub deletes a runner once its job is done.
    pub fn finish_job(&self, name: &str) {
        self.data().runners.retain(|_, r| r.name != name);
    }

    pub fn names(&self) -> Vec<String> {
        self.data()
            .runners
            .values()
            .map(|r| r.name.clone())
            .collect()
    }

    /// How many runners have ever been created.
    pub fn last_id(&self) -> u64 {
        self.data().last_id
    }

    pub fn come_online_at_once(&self, prefix: &str) {
        self.data().online_prefix = Some(prefix.to_owned());
    }

    pub fn release(&self, tag: &str) {
        self.data().releases.insert(0, tag.to_owned());
    }

    /// Workflow runs are finished at once from now on.
    pub fn finish_runs(&self, conclusion: &str) {
        self.data().conclusion = Some(conclusion.to_owned());
    }

    pub fn runs(&self) -> Vec<FakeRun> {
        self.data().runs.clone()
    }

    pub fn add_offline_runner(&self, name: &str) {
        let mut data = self.data();
        data.last_id += 1;
        let id = data.last_id;
        data.runners.insert(id, FakeRunner::new(name, Vec::new()));
    }
}

impl FakeRunner {
    fn new(name: &str, labels: Vec<Value>) -> Self {
        Self {
            name: name.to_owned(),
            labels,
            online: false,
            busy: false,
        }
    }

    fn json(&self, id: u64) -> Value {
        json!({
            "id": id,
            "name": self.name,
            "status": if self.online { "online" } else { "offline" },
            "busy": self.busy,
            "labels": self.labels,
        })
    }
}

fn answer(status: StatusCode, body: Value) -> Answer {
    (status, Json(body))
}

fn error(status: StatusCode) -> Answer {
    answer(status, json!({ "message": status.to_string() }))
}

async fn list(State(github): State<FakeGithub>) -> Answer {
    let data = github.data();
    if data.down {
        return error(StatusCode::NOT_FOUND);
    }
    let runners: Vec<Value> = data.runners.iter().map(|(id, r)| r.json(*id)).collect();
    answer(
        StatusCode::OK,
        json!({ "total_count": runners.len(), "runners": runners }),
    )
}

async fn create(State(github): State<FakeGithub>, Json(body): Json<Value>) -> Answer {
    let mut data = github.data();
    if data.down {
        return error(StatusCode::NOT_FOUND);
    }
    let labels = body["labels"].as_array().unwrap().iter();
    let labels = labels.map(|name| json!({ "name": name })).collect();
    data.last_id += 1;
    let id = data.last_id;
    let name = body["name"].as_str().unwrap();
    let mut runner = FakeRunner::new(name, labels);
    let online_prefix = data.online_prefix.as_deref();
    runner.online = online_prefix.is_some_and(|prefix| name.starts_with(prefix));
    let answer_body = json!({ "runner": runner.json(id), "encoded_jit_config": "abc" });
    data.runners.insert(id, runner);
    answer(StatusCode::CREATED, answer_body)
}

async fn read(State(github): State<FakeGithub>, Path((_, id)): Path<(String, u64)>) -> Answer {
    match github.data().runners.get(&id) {
        Some(runner) => answer(StatusCode::OK, runner.json(id)),
        None => error(StatusCode::NOT_FOUND),
    }
}

async fn delete(State(github): State<FakeGithub>, Path((_, id)): Path<(String, u64)>) -> Answer {
    let mut data = github.data();
    match data.runners.get(&id) {
        None => error(StatusCode::NOT_FOUND),
        Some(runner) if runner.busy => error(StatusCode::UNPROCESSABLE_ENTITY),
        Some(_) => {
            data.runners.remove(&id);
            answer(StatusCode::NO_CONTENT, Value::Null)
        }
    }
}

async fn releases(State(github): State<FakeGithub>) -> Answer {
    let data = github.data();
    if data.down {
        return error(StatusCode::NOT_FOUND);
    }
    let releases = data.releases.iter().map(|tag| {
        let date = &tag.split_once('/').unwrap().1[..8];
        let created_at = format!("{}-{}-{}T00:00:00Z", &date[..4], &date[4..6], &date[6..]);
        json!({ "tag_name": tag, "created_at": created_at })
    });
    answer(StatusCode::OK, releases.collect())
}

async fn dispatch(
    State(github): State<FakeGithub>,
    Path((_, _, workflow)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let mut data = github.data();
    data.runs.push(FakeRun {
        workflow,
        runner_label: body["inputs"]["runner_label"].as_str().unwrap().to_owned(),
        cancelled: false,
    });
    let id = data.runs.len();
    answer(
        StatusCode::OK,
        json!({ "workflow_run_id": id, "html_url": format!("https://github.example/runs/{id}") }),
    )
}

async fn run(
    State(github): State<FakeGithub>,
    Path((_, _, _)): Path<(String, String, u64)>,
) -> Answer {
    let conclusion = &github.data().conclusion;
    let status = if conclusion.is_some() {
        "completed"
    } else {
        "queued"
    };
    answer(
        StatusCode::OK,
        json!({ "status": status, "conclusion": conclusion }),
    )
}

async fn cancel_run(
    State(github): State<FakeGithub>,
    Path((_, _, id)): Path<(String, String, usize)>,
) -> Answer {
    github.data().runs[id - 1].cancelled = true;
    answer(StatusCode::ACCEPTED, json!({}))
}
