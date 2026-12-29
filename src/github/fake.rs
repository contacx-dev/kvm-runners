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
    let runner = FakeRunner::new(body["name"].as_str().unwrap(), labels);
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
