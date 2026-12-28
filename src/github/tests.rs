use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation};
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::releases::{RunnerAsset, runner_asset};
use super::runners::{Repo, RunnerGroup};
use super::*;
use crate::arch::{HostArch, ImageLine};
use crate::config::{CanaryWorkflow, RunnerScope};
use crate::upstream;

const TOKEN: &str = "github_pat_test-secret";
const INSTALLATION_TOKEN: &str = "ghs_test-secret";
const JIT_CONFIG: &str = "jit-config-secret";

/// An App key like the ones GitHub generates. Made on each run, so that no
/// private key sits in the repo.
static APP_KEY: LazyLock<String> =
    LazyLock::new(|| openssl(&["genrsa", "-traditional", "2048"], ""));

fn openssl(args: &[&str], input: &str) -> String {
    let mut child = Command::new("openssl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the tests need openssl");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

fn client_with(server: &MockServer, auth: Auth) -> Client {
    let mut client = Client::with_base(&server.uri(), auth).unwrap();
    client.backoff = Duration::from_millis(1);
    client
}

fn client(server: &MockServer) -> Client {
    client_with(server, Auth::Token(Secret::new(TOKEN)))
}

fn app_client(server: &MockServer) -> Client {
    let key = EncodingKey::from_rsa_pem(APP_KEY.as_bytes()).unwrap();
    client_with(server, Auth::app(42, 7, key))
}

fn org() -> RunnerScope {
    RunnerScope::Org("my-org".into())
}

fn repo() -> RunnerScope {
    RunnerScope::Repo {
        owner: "me".into(),
        name: "app".into(),
    }
}

/// Both kinds of runner, with the path that each one's calls start with.
fn scopes() -> [(RunnerScope, &'static str); 2] {
    [(org(), "/orgs/my-org"), (repo(), "/repos/me/app")]
}

fn runner(id: u64, name: &str) -> Value {
    json!({
        "id": id, "name": name, "os": "unknown", "status": "offline", "busy": false,
        "labels": [{ "id": 0, "name": "kvm", "type": "read-only" }],
    })
}

fn answer(status: u16, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({ "message": message }))
}

fn next_link(url: &str) -> String {
    format!("<{url}>; rel=\"next\", <{url}>; rel=\"last\"")
}

#[tokio::test]
async fn requests_carry_the_expected_headers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/me/app"))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("x-github-api-version", "2022-11-28"))
        .and(header("user-agent", USER_AGENT))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "me/app", "private": true
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        client(&server).repo("me", "app").await.unwrap(),
        Repo {
            full_name: "me/app".into(),
            private: true
        }
    );
}

#[tokio::test]
async fn an_anonymous_client_sends_no_token() {
    let server = MockServer::start().await;
    Mock::given(path("/repos/me/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "me/app", "private": false
        })))
        .mount(&server)
        .await;
    client_with(&server, Auth::Anonymous)
        .repo("me", "app")
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("authorization"));
}

#[tokio::test]
async fn jit_runner_for_an_org_and_a_repo() {
    // Repo runners always send group 1, whatever the caller passes.
    for ((scope, base), group) in scopes().into_iter().zip([3, 1]) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("{base}/actions/runners/generate-jitconfig")))
            .and(body_json(json!({
                "name": "kvmr-bm01-a-1", "runner_group_id": group,
                "labels": ["kvm"], "work_folder": "_work",
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({
                "runner": runner(9, "kvmr-bm01-a-1"), "encoded_jit_config": JIT_CONFIG,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let jit = client(&server)
            .create_jit_runner(&scope, "kvmr-bm01-a-1", 3, &["kvm".into()])
            .await
            .unwrap();
        assert_eq!(jit.runner.id, 9);
        assert_eq!(jit.runner.label_names(), ["kvm"]);
        assert!(!jit.runner.is_online());
        assert_eq!(jit.encoded_jit_config.expose(), JIT_CONFIG);
    }
}

#[tokio::test]
async fn runners_are_listed_over_all_pages() {
    for (scope, base) in scopes() {
        let server = MockServer::start().await;
        let list = format!("{base}/actions/runners");
        Mock::given(method("GET"))
            .and(path(&list))
            .and(query_param("per_page", "100"))
            .and(query_param_is_missing("page"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header(
                        "link",
                        next_link(&format!("{}{list}?per_page=100&page=2", server.uri())),
                    )
                    .set_body_json(json!({ "total_count": 3, "runners": [
                        runner(1, "kvmr-bm01-a-1"), runner(2, "kvmr-bm02-a-1"),
                    ]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(&list))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "total_count": 3, "runners": [runner(3, "kvmr-bm01-a-2")],
            })))
            .expect(1)
            .mount(&server)
            .await;
        let runners = client(&server)
            .list_runners(&scope, "kvmr-bm01-")
            .await
            .unwrap();
        let ids: Vec<_> = runners.iter().map(|r| r.id).collect();
        assert_eq!(ids, [1, 3]);
    }
}

#[tokio::test]
async fn a_next_page_on_another_server_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    next_link("https://elsewhere.example/runners?page=2"),
                )
                .set_body_json(json!({ "runners": [] })),
        )
        .mount(&server)
        .await;
    let err = client(&server).list_runners(&org(), "").await.unwrap_err();
    assert!(err.to_string().contains("elsewhere.example"), "{err}");
}

#[tokio::test]
async fn getting_a_runner_that_is_gone() {
    for (scope, base) in scopes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("{base}/actions/runners/1")))
            .respond_with(ResponseTemplate::new(200).set_body_json(runner(1, "a")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{base}/actions/runners/2")))
            .respond_with(answer(404, "Not Found"))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        assert_eq!(client.get_runner(&scope, 1).await.unwrap().unwrap().id, 1);
        assert_eq!(client.get_runner(&scope, 2).await.unwrap(), None);
    }
}

#[tokio::test]
async fn deleting_runners() {
    for (scope, base) in scopes() {
        let server = MockServer::start().await;
        for (id, response) in [
            (1, ResponseTemplate::new(204)),
            (2, answer(404, "Not Found")),
            (3, answer(422, "Runner is currently running a job")),
            (4, answer(403, "Resource not accessible by integration")),
        ] {
            Mock::given(method("DELETE"))
                .and(path(format!("{base}/actions/runners/{id}")))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = client(&server);
        client.delete_runner(&scope, 1).await.unwrap();
        client.delete_runner(&scope, 2).await.unwrap();
        assert!(matches!(
            client.delete_runner(&scope, 3).await,
            Err(Error::RunnerBusy(3))
        ));
        // A missing permission is no rate limit, so it isn't retried.
        let err = client.delete_runner(&scope, 4).await.unwrap_err();
        assert_eq!(err.status(), Some(StatusCode::FORBIDDEN));
        assert!(err.to_string().contains("not accessible"), "{err}");
    }
}

#[tokio::test]
async fn guard_endpoints() {
    let server = MockServer::start().await;
    let group = "/orgs/my-org/actions/runner-groups/3";
    Mock::given(path(group))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 3, "name": "Builders", "visibility": "selected",
            "allows_public_repositories": true,
        })))
        .mount(&server)
        .await;
    Mock::given(path(format!("{group}/repositories")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 1,
            "repositories": [{ "full_name": "my-org/docs", "private": false }],
        })))
        .mount(&server)
        .await;
    Mock::given(path("/orgs/my-org/repos"))
        .and(query_param("type", "public"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "full_name": "my-org/docs", "private": false },
            { "full_name": "my-org/site", "private": false },
        ])))
        .mount(&server)
        .await;
    let client = client(&server);
    assert_eq!(
        client.runner_group("my-org", 3).await.unwrap(),
        RunnerGroup {
            name: "Builders".into(),
            visibility: "selected".into(),
            allows_public_repositories: true,
        }
    );
    assert_eq!(
        client.runner_group_repos("my-org", 3).await.unwrap().len(),
        1
    );
    assert_eq!(client.public_org_repos("my-org").await.unwrap().len(), 2);
}

#[tokio::test]
async fn canary_dispatch_and_run() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/repos/my-org/canary/actions/workflows/canary.yml/dispatches",
        ))
        .and(body_json(json!({
            "ref": "main", "inputs": { "runner_label": "kvmr-canary-bm01" },
            "return_run_details": true,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "workflow_run_id": 5, "run_url": "u", "html_url": "h",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/my-org/canary/actions/runs/5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 5, "status": "in_progress", "conclusion": null,
        })))
        .mount(&server)
        .await;
    let canary = CanaryWorkflow {
        repo: "my-org/canary".into(),
        workflow: "canary.yml".into(),
        git_ref: "main".into(),
    };
    let client = client(&server);
    let run = client
        .dispatch_canary(&canary, "kvmr-canary-bm01")
        .await
        .unwrap();
    assert_eq!(run.workflow_run_id, 5);
    let run = client.workflow_run("my-org/canary", 5).await.unwrap();
    assert_eq!((run.status.as_str(), run.conclusion), ("in_progress", None));
}

#[tokio::test]
async fn server_errors_are_retried() {
    let server = MockServer::start().await;
    Mock::given(path("/repos/me/app"))
        .respond_with(answer(502, "Server Error"))
        .up_to_n_times(4)
        .expect(4)
        .mount(&server)
        .await;
    Mock::given(path("/repos/me/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "me/app", "private": true
        })))
        .expect(1)
        .mount(&server)
        .await;
    client(&server).repo("me", "app").await.unwrap();
}

#[tokio::test]
async fn retries_end_after_five_attempts() {
    let server = MockServer::start().await;
    Mock::given(path("/repos/me/app"))
        .respond_with(ResponseTemplate::new(503))
        .expect(5)
        .mount(&server)
        .await;
    let err = client(&server).repo("me", "app").await.unwrap_err();
    assert_eq!(err.status(), Some(StatusCode::SERVICE_UNAVAILABLE));
}

#[tokio::test]
async fn connection_errors_are_retried() {
    // Nothing listens on port 1.
    let mut client = Client::with_base("http://127.0.0.1:1", Auth::Anonymous).unwrap();
    client.backoff = Duration::from_millis(10);
    let started = std::time::Instant::now();
    let err = client.repo("me", "app").await.unwrap_err();
    assert!(matches!(err, Error::Transport { .. }), "{err}");
    // Four waits, each at least half of 10, 20, 40 and 80 ms.
    assert!(started.elapsed() >= Duration::from_millis(75));
}

#[tokio::test]
async fn a_short_retry_after_is_waited_out() {
    let server = MockServer::start().await;
    Mock::given(path("/repos/me/app"))
        .respond_with(answer(429, "Too many requests").insert_header("retry-after", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/repos/me/app"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "me/app", "private": true
        })))
        .mount(&server)
        .await;
    let started = std::time::Instant::now();
    client(&server).repo("me", "app").await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(900));
}

#[tokio::test]
async fn a_long_rate_limit_fails_at_once_and_stops_further_calls() {
    let reset = Utc::now().timestamp() + 1800;
    let server = MockServer::start().await;
    Mock::given(path("/repos/me/app"))
        .respond_with(
            answer(403, "API rate limit exceeded")
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.to_string()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = client(&server);
    for _ in 0..2 {
        match client.repo("me", "app").await {
            Err(Error::RateLimited { until, .. }) => assert_eq!(until.timestamp(), reset),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn rate_limits_are_told_apart_from_missing_permissions() {
    let now = Utc::now();
    let verdict =
        |status: StatusCode, message: &str| judge(status, &HeaderMap::new(), message, now);
    assert!(matches!(
        verdict(StatusCode::FORBIDDEN, "You have exceeded a secondary rate limit"),
        Verdict::RateLimited(until) if until == now + DEFAULT_RATE_LIMIT_WAIT
    ));
    assert!(matches!(
        verdict(StatusCode::TOO_MANY_REQUESTS, ""),
        Verdict::RateLimited(_)
    ));
    assert!(matches!(
        verdict(StatusCode::FORBIDDEN, "Resource not accessible"),
        Verdict::Fail
    ));
}

/// Mounts the token endpoint. Its tokens last for `minutes`.
async fn mount_installation_token(server: &MockServer, minutes: i64, calls: u64) {
    Mock::given(method("POST"))
        .and(path("/app/installations/7/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "token": INSTALLATION_TOKEN,
            "expires_at": (Utc::now() + TimeDelta::minutes(minutes)).to_rfc3339(),
        })))
        .expect(calls)
        .mount(server)
        .await;
}

async fn mount_repo_for_installation(server: &MockServer) {
    Mock::given(path("/repos/me/app"))
        .and(header(
            "authorization",
            format!("Bearer {INSTALLATION_TOKEN}"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "full_name": "me/app", "private": true
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn an_app_token_is_reused_until_it_is_about_to_expire() {
    // GitHub's tokens last an hour. One that lasts 4 minutes is always too old.
    for (minutes, calls) in [(60, 1), (4, 3)] {
        let server = MockServer::start().await;
        mount_installation_token(&server, minutes, calls).await;
        mount_repo_for_installation(&server).await;
        let client = app_client(&server);
        for _ in 0..3 {
            client.repo("me", "app").await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_refused_app_token_is_replaced() {
    let server = MockServer::start().await;
    mount_installation_token(&server, 60, 2).await;
    Mock::given(path("/repos/me/app"))
        .respond_with(answer(401, "Bad credentials"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_repo_for_installation(&server).await;
    let client = app_client(&server);
    client.repo("me", "app").await.unwrap_err();
    client.repo("me", "app").await.unwrap();
}

#[tokio::test]
async fn the_app_jwt_has_the_expected_claims() {
    let server = MockServer::start().await;
    mount_installation_token(&server, 60, 1).await;
    mount_repo_for_installation(&server).await;
    app_client(&server).repo("me", "app").await.unwrap();

    let requests: Vec<Request> = server.received_requests().await.unwrap();
    let auth = requests[0].headers["authorization"].to_str().unwrap();
    let public = openssl(&["rsa", "-pubout"], &APP_KEY);
    #[derive(Deserialize)]
    struct Claims {
        iat: i64,
        exp: i64,
        iss: String,
    }
    let claims = jsonwebtoken::decode::<Claims>(
        auth.strip_prefix("Bearer ").unwrap(),
        &DecodingKey::from_rsa_pem(public.as_bytes()).unwrap(),
        &Validation::new(Algorithm::RS256),
    )
    .unwrap()
    .claims;
    assert_eq!(claims.iss, "42");
    assert_eq!(claims.exp - claims.iat, 600);
    assert!((Utc::now().timestamp() - 60 - claims.iat).abs() <= 2);
}

#[test]
fn credentials_are_read_from_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, text: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, text).unwrap();
        file
    };
    let token = |path| Auth::from_config(&GithubAuth::Token { path });
    assert!(matches!(
        token(file("good", &format!("{TOKEN}\n"))),
        Ok(Auth::Token(secret)) if secret.expose() == TOKEN
    ));
    for (name, text) in [("empty", " \n"), ("two", "one two")] {
        let Err(err) = token(file(name, text)) else {
            panic!("{name} was accepted");
        };
        assert!(err.to_string().contains(name), "{err}");
    }
    assert!(token(dir.path().join("missing")).is_err());

    let app = |path| {
        Auth::from_config(&GithubAuth::App {
            app_id: 1,
            installation_id: 2,
            private_key_path: path,
        })
    };
    assert!(app(file("key.pem", &APP_KEY)).is_ok());
    assert!(app(file("bad.pem", "not a key")).is_err());
}

#[test]
fn next_page_is_read_from_the_link_header() {
    let link = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(LINK, value.parse().unwrap());
        next_page(&headers)
    };
    assert_eq!(
        link("<https://x/1>; rel=\"prev\", <https://x/3>; rel=\"next\"").as_deref(),
        Some("https://x/3")
    );
    assert_eq!(link("<https://x/1>; rel=\"prev\""), None);
    assert_eq!(next_page(&HeaderMap::new()), None);
}

fn runner_release(digest: Option<&str>, body: &str) -> Release {
    serde_json::from_value(json!({
        "tag_name": "v2.339.1", "created_at": "2026-12-01T00:00:00Z", "body": body,
        "assets": [{
            "name": "actions-runner-linux-x64-2.339.1.tar.gz",
            "browser_download_url": "https://github.example/x64", "digest": digest,
        }],
    }))
    .unwrap()
}

#[test]
fn the_runner_checksum_comes_from_the_digest_or_the_text() {
    let (a, b) = ("a".repeat(64), "b".repeat(64));
    let text = format!("- x.tar.gz <!-- BEGIN SHA linux-x64 -->{b}<!-- END SHA linux-x64 -->");
    let digest = format!("sha256:{a}");
    let asset = runner_asset(&runner_release(Some(&digest), &text), HostArch::X64).unwrap();
    assert_eq!(asset.sha256, a);
    assert_eq!(asset.url, "https://github.example/x64");
    let asset = runner_asset(&runner_release(None, &text), HostArch::X64).unwrap();
    assert_eq!(asset.sha256, b);

    // No checksum, one that isn't a SHA-256, and no download for arm64.
    assert!(runner_asset(&runner_release(None, "text"), HostArch::X64).is_err());
    assert!(runner_asset(&runner_release(Some("sha256:12"), ""), HostArch::X64).is_err());
    assert!(runner_asset(&runner_release(Some(&digest), &text), HostArch::Arm64).is_err());
}

#[tokio::test]
async fn downloads_are_checked() {
    let server = MockServer::start().await;
    Mock::given(path("/runner.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"agent"))
        .mount(&server)
        .await;
    Mock::given(path("/repos/me/app/tarball/ubuntu24%2F20261129.29"))
        .and(header("authorization", format!("Bearer {TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"source"))
        .mount(&server)
        .await;
    Mock::given(path("/repos/me/app/commits/ubuntu24%2F20261129.29"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "sha": "abc" })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("file");
    let client = client(&server);

    let tag = "ubuntu24/20261129.29";
    client.download_tarball("me/app", tag, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"source");
    assert_eq!(client.tag_commit("me/app", tag).await.unwrap(), "abc");

    let mut asset = RunnerAsset {
        name: "runner.tar.gz".into(),
        url: format!("{}/runner.tar.gz", server.uri()),
        sha256: "d4f0bc5a29de06b510f9aa428f1eedba926012b591fef7a518e776a7c9bd1824".into(),
    };
    assert_eq!(asset.sha256, sha256_of(b"agent"));
    client.download_runner(&asset, &dest).await.unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"agent");
    let requests = server.received_requests().await.unwrap();
    let last = requests.last().unwrap();
    assert!(!last.headers.contains_key("authorization"));

    asset.sha256 = "0".repeat(64);
    let err = client.download_runner(&asset, &dest).await.unwrap_err();
    assert!(err.to_string().contains("SHA-256"), "{err}");
    assert!(!dest.exists());
}

fn sha256_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn release(tag: &str, created: &str) -> Value {
    json!({ "tag_name": tag, "created_at": format!("{created}T12:00:00Z") })
}

/// Serves each list as one page of releases, and says how many were read.
async fn releases_server(pages: Vec<Vec<Value>>) -> MockServer {
    let server = MockServer::start().await;
    let base = format!("{}/repos/up/images/releases", server.uri());
    let count = pages.len();
    for (index, releases) in pages.into_iter().enumerate() {
        let number = index + 1;
        let mut response = ResponseTemplate::new(200).set_body_json(releases);
        if number < count {
            response =
                response.insert_header("link", next_link(&format!("{base}?page={}", number + 1)));
        }
        let mock = Mock::given(path("/repos/up/images/releases"));
        let mock = if number == 1 {
            mock.and(query_param_is_missing("page"))
        } else {
            mock.and(query_param("page", number.to_string()))
        };
        mock.respond_with(response).mount(&server).await;
    }
    server
}

async fn latest_and_pages_read(
    pages: Vec<Vec<Value>>,
    line: ImageLine,
    prereleases: bool,
) -> (Option<String>, usize) {
    let server = releases_server(pages).await;
    let latest = upstream::latest(&client(&server), "up/images", line, prereleases)
        .await
        .unwrap();
    let read = server.received_requests().await.unwrap().len();
    (latest.map(|v| v.to_string()), read)
}

#[tokio::test]
async fn latest_reads_past_an_unsorted_list() {
    // The newest ubuntu24 release sits on page 2, behind an older one. Page 3 is
    // clearly older, so page 4 isn't read.
    let pages = vec![
        vec![
            release("ubuntu24-arm64/20261213.212", "2026-12-14"),
            release("ubuntu24/20261122.23", "2026-11-23"),
            release("win25/20261213.1", "2026-12-14"),
        ],
        vec![release("ubuntu24/20261129.29", "2026-11-30")],
        vec![release("ubuntu24/20261101.9", "2026-11-02")],
        vec![release("ubuntu24/20261230.1", "2026-10-01")],
    ];
    assert_eq!(
        latest_and_pages_read(pages.clone(), ImageLine::Ubuntu24, false).await,
        (Some("ubuntu24/20261129.29".into()), 3)
    );
    assert_eq!(
        latest_and_pages_read(pages, ImageLine::Ubuntu24Arm64, false)
            .await
            .0,
        Some("ubuntu24-arm64/20261213.212".into())
    );
}

#[tokio::test]
async fn latest_skips_drafts_and_prereleases() {
    let mut draft = release("ubuntu24/20261220.1", "2026-12-21");
    draft["draft"] = true.into();
    let mut prerelease = release("ubuntu24/20261213.1", "2026-12-14");
    prerelease["prerelease"] = true.into();
    let page = vec![
        draft,
        prerelease,
        release("ubuntu24/20261129.29", "2026-11-30"),
    ];
    for (prereleases, expected) in [
        (false, "ubuntu24/20261129.29"),
        (true, "ubuntu24/20261213.1"),
    ] {
        assert_eq!(
            latest_and_pages_read(vec![page.clone()], ImageLine::Ubuntu24, prereleases)
                .await
                .0
                .as_deref(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn latest_gives_up_after_ten_pages_without_a_match() {
    let pages = vec![vec![release("win25/20261213.1", "2026-12-14")]; 12];
    assert_eq!(
        latest_and_pages_read(pages, ImageLine::Ubuntu24, false).await,
        (None, 10)
    );
}

/// Collects everything that is logged.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs calls that work, that are retried and that fail, with every log level
/// on. No secret may show up in the log, in an error or in `Debug` output.
///
/// The subscriber is global, because tracing would otherwise cache "disabled"
/// for log calls that a parallel test reaches first. So the log also holds what
/// the other tests in this run write, and none of that may hold a secret either.
#[tokio::test]
async fn secrets_never_reach_logs_or_errors() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let server = MockServer::start().await;
    mount_installation_token(&server, 60, 1).await;
    Mock::given(path("/orgs/my-org/actions/runners/generate-jitconfig"))
        .respond_with(answer(500, "Server Error"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/orgs/my-org/actions/runners/generate-jitconfig"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "runner": runner(9, "a"), "encoded_jit_config": JIT_CONFIG,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    // An answer that holds the config but can't be read.
    Mock::given(path("/orgs/my-org/actions/runners/generate-jitconfig"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({ "runner": 1, "encoded_jit_config": JIT_CONFIG })),
        )
        .mount(&server)
        .await;

    let client = app_client(&server);
    let jit = client
        .create_jit_runner(&org(), "a", 1, &["kvm".into()])
        .await
        .unwrap();
    let err = client
        .create_jit_runner(&org(), "a", 1, &["kvm".into()])
        .await
        .unwrap_err();
    let requests = server.received_requests().await.unwrap();
    let jwt = requests[0].headers["authorization"].to_str().unwrap();
    let jwt = jwt.strip_prefix("Bearer ").unwrap();

    let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged
            .lines()
            .any(|line| line.contains("generate-jitconfig") && line.contains("Trying again")),
        "the retry wasn't logged"
    );
    let output = format!("{logged}\n{jit:?}\n{err}\n{err:?}");
    for secret in [JIT_CONFIG, INSTALLATION_TOKEN, TOKEN, jwt] {
        assert!(!output.contains(secret), "a secret is in: {output}");
    }
}
