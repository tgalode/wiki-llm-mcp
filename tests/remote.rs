//! The whole OAuth flow and authenticated MCP calls, through the real router.

use std::fs;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::{tempdir, TempDir};
use tower::ServiceExt;
use wiki_llm_mcp::init::{init, RULES_FILE};
use wiki_llm_mcp::notes::NotesAccess;
use wiki_llm_mcp::oauth::{normalize_public_url, Lifetimes, OAuthConfig};
use wiki_llm_mcp::remote::{build_app, build_app_with, revoke_all, state_dir, Allowed};
use wiki_llm_mcp::vault::{canonical, Vault};

const BASE: &str = "https://wiki.example.com";
const HOST: &str = "wiki.example.com";
const SECRET: &str = "correct horse battery staple";
const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "a-long-enough-verifier-for-pkce-0123456789-abcdef";

struct Harness {
    dir: TempDir,
    app: Router,
}

fn harness_with(lifetimes: Lifetimes) -> Harness {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    fs::write(dir.path().join("wiki/page.md"), "# Page\nremote content").unwrap();
    let vault = Vault::open(dir.path()).unwrap();
    let config = OAuthConfig {
        public_url: BASE.to_string(),
        secret: SECRET.to_string(),
        state_dir: state_dir(&vault).unwrap(),
        extra_redirects: vec![],
        lifetimes,
    };
    let app = build_app(vault, config, Allowed::default()).unwrap();
    Harness { dir, app }
}

fn harness() -> Harness {
    harness_with(Lifetimes::default())
}

/// A server whose owner allowed everything; `link_lifetime` overrides how
/// long upload links and rules proposals live.
fn harness_allowing(link_lifetime: Option<Duration>) -> Harness {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    fs::write(dir.path().join("wiki/page.md"), "# Page\nremote content").unwrap();
    let vault = Vault::open(dir.path()).unwrap();
    let config = OAuthConfig {
        public_url: BASE.to_string(),
        secret: SECRET.to_string(),
        state_dir: state_dir(&vault).unwrap(),
        extra_redirects: vec![],
        lifetimes: Lifetimes::default(),
    };
    let allowed = Allowed {
        delete: true,
        upload: true,
        rules: true,
        notes: None,
    };
    let app = match link_lifetime {
        Some(lifetime) => build_app_with(vault, config, allowed, lifetime),
        None => build_app(vault, config, allowed),
    };
    Harness {
        dir,
        app: app.unwrap(),
    }
}

fn challenge() -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))
}

fn encode(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

async fn body_text(response: Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

impl Harness {
    async fn send(&self, request: Request<Body>) -> Response {
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn get(&self, path: &str) -> Response {
        let request = Request::get(path)
            .header(header::HOST, HOST)
            .body(Body::empty())
            .unwrap();
        self.send(request).await
    }

    async fn post_form(&self, path: &str, pairs: &[(&str, &str)]) -> Response {
        let request = Request::post(path)
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(encode(pairs)))
            .unwrap();
        self.send(request).await
    }

    async fn register_redirect(&self, redirect: &str) -> Response {
        let body = json!({"redirect_uris":[redirect],"client_name":"Claude <b>"});
        let request = Request::post("/register")
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(request).await
    }

    async fn client(&self) -> String {
        let response = self.register_redirect(CALLBACK).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
        body["client_id"].as_str().unwrap().to_string()
    }

    async fn submit_secret(&self, client: &str, secret: &str) -> Response {
        let challenge = challenge();
        self.post_form(
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", client),
                ("redirect_uri", CALLBACK),
                ("state", "xyz"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("secret", secret),
            ],
        )
        .await
    }

    async fn code(&self, client: &str) -> String {
        let response = self.submit_secret(client, SECRET).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()[header::LOCATION].to_str().unwrap();
        let url = url::Url::parse(location).unwrap();
        assert!(location.starts_with(CALLBACK), "{location}");
        let get = |name: &str| {
            url.query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        assert_eq!(get("state").as_deref(), Some("xyz"));
        assert_eq!(get("iss").as_deref(), Some(BASE));
        get("code").unwrap()
    }

    async fn exchange(&self, client: &str, code: &str, verifier: &str) -> Response {
        self.post_form(
            "/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", CALLBACK),
                ("client_id", client),
                ("code_verifier", verifier),
            ],
        )
        .await
    }

    async fn tokens(&self, client: &str) -> Value {
        let code = self.code(client).await;
        let response = self.exchange(client, &code, VERIFIER).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        serde_json::from_str(&body_text(response).await).unwrap()
    }

    async fn refresh(&self, client: &str, refresh: &str) -> Response {
        self.post_form(
            "/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh),
                ("client_id", client),
            ],
        )
        .await
    }

    async fn mcp(&self, token: Option<&str>, message: Value) -> Response {
        let mut request = Request::post("/mcp")
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        self.send(request.body(Body::from(message.to_string())).unwrap())
            .await
    }
}

impl Harness {
    async fn access(&self) -> String {
        let client = self.client().await;
        self.tokens(&client).await["access_token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Calls a tool and returns the `result` of the answer.
    async fn call(&self, access: &str, name: &str, arguments: Value) -> Value {
        let message = json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}});
        let response = self.mcp(Some(access), message).await;
        let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
        answer["result"].clone()
    }

    /// Asks for an upload link and returns its path on the server.
    async fn upload_path(&self, access: &str, arguments: Value) -> String {
        let result = self.call(access, "upload_link", arguments).await;
        let text = result["content"][0]["text"].as_str().unwrap();
        let link: Value = serde_json::from_str(text).unwrap();
        let url = link["url"].as_str().unwrap();
        assert!(url.starts_with(&format!("{BASE}/upload/")), "{url}");
        url[BASE.len()..].to_string()
    }

    async fn put(&self, path: &str, body: &[u8]) -> Response {
        let request = Request::put(path)
            .header(header::HOST, HOST)
            .body(Body::from(body.to_vec()))
            .unwrap();
        self.send(request).await
    }
}

fn tools_list() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
}

#[tokio::test]
async fn an_anonymous_call_points_to_the_discovery_document() {
    let h = harness();
    let response = h.mcp(None, tools_list()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let challenge = response.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap();
    assert!(challenge.contains(&format!(
        "resource_metadata=\"{BASE}/.well-known/oauth-protected-resource\""
    )));
}

#[tokio::test]
async fn discovery_documents_describe_the_server() {
    let h = harness();
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let body: Value = serde_json::from_str(&body_text(h.get(path).await).await).unwrap();
        assert_eq!(body["resource"], format!("{BASE}/mcp"));
        assert_eq!(body["authorization_servers"][0], BASE);
    }
    let response = h.get("/.well-known/oauth-authorization-server").await;
    let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(body["issuer"], BASE);
    assert_eq!(body["registration_endpoint"], format!("{BASE}/register"));
    assert_eq!(body["code_challenge_methods_supported"][0], "S256");
    assert_eq!(body["token_endpoint_auth_methods_supported"][0], "none");
    assert!(body["scopes_supported"]
        .to_string()
        .contains("offline_access"));
}

#[tokio::test]
async fn full_flow_gives_access_to_the_vault_tools() {
    let h = harness();
    let client = h.client().await;
    let tokens = h.tokens(&client).await;
    assert_eq!(tokens["token_type"], "Bearer");
    let access = tokens["access_token"].as_str().unwrap();

    let response = h.mcp(Some(access), tools_list()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = body_text(response).await;
    // Deleting, uploading and proposing rules are offered only when the
    // owner allowed them.
    assert!(
        text.contains("apply_changes")
            && !text.contains("\"delete\"")
            && !text.contains("upload_link")
            && !text.contains("propose_rules"),
        "{text}"
    );
    let response = h.get("/rules/anything").await;
    assert_ne!(response.status(), StatusCode::OK);
    let response = h.post_form("/rules/anything", &[("secret", SECRET)]).await;
    assert_ne!(response.status(), StatusCode::OK);
    let response = h.get("/upload/anything").await;
    assert_ne!(response.status(), StatusCode::OK);
    let response = h.put("/upload/anything/x.pdf", b"x").await;
    assert_ne!(response.status(), StatusCode::CREATED);

    let read = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"read_page","arguments":{"path":"wiki/page.md"}}});
    let response = h.mcp(Some(access), read).await;
    assert!(body_text(response).await.contains("remote content"));
}

#[tokio::test]
async fn the_consent_page_shows_who_asks_and_escapes_it() {
    let h = harness();
    let client = h.client().await;
    let path = format!(
        "/authorize?{}",
        encode(&[
            ("response_type", "code"),
            ("client_id", &client),
            ("redirect_uri", CALLBACK),
            ("state", "\"><script>x</script>"),
            ("code_challenge", &challenge()),
            ("code_challenge_method", "S256"),
        ])
    );
    let response = h.get(&path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .contains("frame-ancestors 'none'"));
    let page = body_text(response).await;
    assert!(page.contains("claude.ai") && page.contains("Claude &lt;b&gt;"));
    assert!(!page.contains("<script>") && !page.contains("Claude <b>"));
}

#[tokio::test]
async fn registration_refuses_unknown_callbacks() {
    let h = harness();
    for uri in [
        "https://evil.example/cb",
        "http://evil.example/cb",
        "not a url",
    ] {
        let response = h.register_redirect(uri).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
    }
    let response = h.register_redirect("http://localhost:3118/callback").await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn a_forged_client_cannot_use_another_callback() {
    let h = harness();
    let forged = URL_SAFE_NO_PAD
        .encode(json!({"redirect_uris":["https://evil.example/cb"],"name":"x"}).to_string());
    let challenge = challenge();
    let response = h
        .post_form(
            "/authorize",
            &[
                ("response_type", "code"),
                ("client_id", &forged),
                ("redirect_uri", "https://evil.example/cb"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("secret", SECRET),
            ],
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response.headers().get(header::LOCATION).is_none());
}

#[tokio::test]
async fn loopback_clients_may_use_any_port_but_not_any_path() {
    let h = harness();
    let response = h.register_redirect("http://localhost/callback").await;
    let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
    let client = body["client_id"].as_str().unwrap().to_string();
    let attempt = |redirect: &'static str| {
        let path = format!(
            "/authorize?{}",
            encode(&[
                ("response_type", "code"),
                ("client_id", &client),
                ("redirect_uri", redirect),
                ("code_challenge", &challenge()),
                ("code_challenge_method", "S256"),
            ])
        );
        path
    };
    assert_eq!(
        h.get(&attempt("http://localhost:3118/callback"))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        h.get(&attempt("http://localhost:3118/other"))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn pkce_is_mandatory() {
    let h = harness();
    let client = h.client().await;
    for (method, value) in [("plain", "x".repeat(43)), ("S256", "short".to_string())] {
        let path = format!(
            "/authorize?{}",
            encode(&[
                ("response_type", "code"),
                ("client_id", &client),
                ("redirect_uri", CALLBACK),
                ("code_challenge", &value),
                ("code_challenge_method", method),
            ])
        );
        assert_eq!(h.get(&path).await.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn a_wrong_secret_issues_nothing() {
    let h = harness();
    let client = h.client().await;
    let response = h.submit_secret(&client, "wrong").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().get(header::LOCATION).is_none());
}

#[tokio::test]
async fn repeated_failures_block_login_even_with_the_right_secret() {
    let h = harness();
    let client = h.client().await;
    for _ in 0..10 {
        h.submit_secret(&client, "wrong").await;
    }
    let response = h.submit_secret(&client, SECRET).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_wrong_verifier_fails_and_burns_the_code() {
    let h = harness();
    let client = h.client().await;
    let code = h.code(&client).await;
    let wrong = "b".repeat(43);
    assert_eq!(
        h.exchange(&client, &code, &wrong).await.status(),
        StatusCode::BAD_REQUEST
    );
    let response = h.exchange(&client, &code, VERIFIER).await;
    assert!(body_text(response).await.contains("invalid_grant"));
}

#[tokio::test]
async fn a_code_works_only_once() {
    let h = harness();
    let client = h.client().await;
    let code = h.code(&client).await;
    assert_eq!(
        h.exchange(&client, &code, VERIFIER).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        h.exchange(&client, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn a_code_is_bound_to_its_client() {
    let h = harness();
    let client = h.client().await;
    let other = {
        let response = h.register_redirect("http://localhost/cb").await;
        let body: Value = serde_json::from_str(&body_text(response).await).unwrap();
        body["client_id"].as_str().unwrap().to_string()
    };
    let code = h.code(&client).await;
    assert_eq!(
        h.exchange(&other, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn an_expired_code_is_refused() {
    let h = harness_with(Lifetimes {
        code_secs: 0,
        ..Lifetimes::default()
    });
    let client = h.client().await;
    let code = h.code(&client).await;
    assert_eq!(
        h.exchange(&client, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn an_expired_access_token_is_refused_but_can_be_refreshed() {
    let h = harness_with(Lifetimes {
        access_secs: 0,
        ..Lifetimes::default()
    });
    let client = h.client().await;
    let tokens = h.tokens(&client).await;
    let response = h
        .mcp(Some(tokens["access_token"].as_str().unwrap()), tools_list())
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap()
        .contains("invalid_token"));
    let refreshed = h
        .refresh(&client, tokens["refresh_token"].as_str().unwrap())
        .await;
    assert_eq!(refreshed.status(), StatusCode::OK);
}

#[tokio::test]
async fn refresh_tokens_rotate_and_replay_is_refused() {
    let h = harness();
    let client = h.client().await;
    let first = h.tokens(&client).await;
    let old = first["refresh_token"].as_str().unwrap();

    let response = h.refresh(&client, old).await;
    assert_eq!(response.status(), StatusCode::OK);
    let second: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_ne!(second["refresh_token"], first["refresh_token"]);
    let new_access = second["access_token"].as_str().unwrap();
    assert_eq!(
        h.mcp(Some(new_access), tools_list()).await.status(),
        StatusCode::OK
    );

    let replay = h.refresh(&client, old).await;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    assert!(body_text(replay).await.contains("invalid_grant"));
}

#[tokio::test]
async fn a_refresh_token_is_bound_to_its_client() {
    let h = harness();
    let client = h.client().await;
    let tokens = h.tokens(&client).await;
    let refresh = tokens["refresh_token"].as_str().unwrap();
    assert_eq!(
        h.refresh("someone-else", refresh).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(h.refresh(&client, refresh).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn revoking_disconnects_clients_at_once() {
    let h = harness();
    let client = h.client().await;
    let tokens = h.tokens(&client).await;
    let access = tokens["access_token"].as_str().unwrap();
    assert_eq!(
        h.mcp(Some(access), tools_list()).await.status(),
        StatusCode::OK
    );

    let vault = Vault::open(h.dir.path()).unwrap();
    assert_eq!(revoke_all(&vault).unwrap(), 1);

    assert_eq!(
        h.mcp(Some(access), tools_list()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.refresh(&client, tokens["refresh_token"].as_str().unwrap())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn tokens_are_stored_hashed_private_and_out_of_git() {
    let h = harness();
    let client = h.client().await;
    let tokens = h.tokens(&client).await;

    let vault = Vault::open(h.dir.path()).unwrap();
    let dir = state_dir(&vault).unwrap();
    let file = dir.join("tokens.json");
    let stored = fs::read_to_string(&file).unwrap();
    for field in ["access_token", "refresh_token"] {
        assert!(!stored.contains(tokens[field].as_str().unwrap()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert!(dir.starts_with(canonical(h.dir.path()).unwrap().join(".git")));
}

#[tokio::test]
async fn a_token_in_the_url_is_ignored() {
    let h = harness();
    let client = h.client().await;
    let tokens = h.tokens(&client).await;
    let request = Request::post(format!(
        "/mcp?access_token={}",
        tokens["access_token"].as_str().unwrap()
    ))
    .header(header::HOST, HOST)
    .header(header::CONTENT_TYPE, "application/json")
    .header(header::ACCEPT, "application/json, text/event-stream")
    .body(Body::from(tools_list().to_string()))
    .unwrap();
    assert_eq!(h.send(request).await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_unexpected_host_is_refused() {
    let h = harness();
    let client = h.client().await;
    let tokens = h.tokens(&client).await;
    let request = Request::post("/mcp")
        .header(header::HOST, "attacker.example")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", tokens["access_token"].as_str().unwrap()),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(tools_list().to_string()))
        .unwrap();
    assert_eq!(h.send(request).await.status(), StatusCode::FORBIDDEN);
}

#[test]
fn startup_refuses_weak_or_unsafe_settings() {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    let vault = Vault::open(dir.path()).unwrap();
    let config = |url: &str, secret: &str| OAuthConfig {
        public_url: url.to_string(),
        secret: secret.to_string(),
        state_dir: state_dir(&vault).unwrap(),
        extra_redirects: vec![],
        lifetimes: Lifetimes::default(),
    };
    assert!(build_app(vault.clone(), config(BASE, "too short"), Allowed::default()).is_err());
    for url in [
        "http://wiki.example.com",
        "https://x.example/path",
        "nonsense",
    ] {
        assert!(
            build_app(vault.clone(), config(url, SECRET), Allowed::default()).is_err(),
            "{url}"
        );
    }
    assert!(normalize_public_url("http://127.0.0.1:8787").is_ok());
    assert_eq!(
        normalize_public_url("https://a.example/").unwrap(),
        "https://a.example"
    );
}

#[tokio::test]
async fn an_allowed_delete_tool_deletes_through_mcp() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let response = h.mcp(Some(&access), tools_list()).await;
    let text = body_text(response).await;
    assert!(
        text.contains("\"delete\"")
            && text.contains("upload_link")
            && text.contains("propose_rules"),
        "{text}"
    );

    let result = h
        .call(
            &access,
            "delete",
            json!({"reason":"asked by the owner","paths":["wiki/page.md"]}),
        )
        .await;
    assert_ne!(result["isError"], true, "{result}");
    assert!(!h.dir.path().join("wiki/page.md").exists());
}

#[tokio::test]
async fn an_upload_link_lets_the_owner_add_files_without_a_token() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let path = h.upload_path(&access, json!({})).await;

    let response = h.get(&path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_string();
    assert!(policy.contains("script-src 'nonce-"), "{policy}");
    let page = body_text(response).await;
    assert!(page.contains("<code>raw/</code>"), "{page}");

    let bytes = [0u8, 159, 146, 150, 255];
    let response = h
        .put(&format!("{path}/Relev%C3%A9%20de%20compte.pdf"), &bytes)
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let report: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(report["pages_changed"][0], "raw/Relevé de compte.pdf");
    assert_eq!(
        fs::read(h.dir.path().join("raw/Relevé de compte.pdf")).unwrap(),
        bytes
    );

    // Never replaced, and the first content stays.
    let again = h
        .put(&format!("{path}/Relev%C3%A9%20de%20compte.pdf"), b"other")
        .await;
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    assert!(body_text(again).await.contains("already exists"));
    assert_eq!(
        fs::read(h.dir.path().join("raw/Relevé de compte.pdf")).unwrap(),
        bytes
    );

    let listed = h
        .call(&access, "list_files", json!({"prefix":"raw/"}))
        .await;
    let text = listed["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Relevé de compte.pdf"), "{text}");
}

#[tokio::test]
async fn an_upload_link_is_bound_to_its_folder() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let path = h
        .upload_path(&access, json!({"folder":"raw/invoices/"}))
        .await;

    let response = h.put(&format!("{path}/a.pdf"), b"a").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(h.dir.path().join("raw/invoices/a.pdf").exists());

    for name in [
        "..%2Fescaped.pdf",
        "sub%2Fdeeper.pdf",
        "..",
        ".hidden.pdf",
        "back%5Cslash.pdf",
        "new%0Aline.pdf",
        "%20",
    ] {
        let response = h.put(&format!("{path}/{name}"), b"x").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
    }
    assert!(!h.dir.path().join("raw/escaped.pdf").exists());
    assert!(!h.dir.path().join("raw/invoices/sub").exists());

    for folder in ["../outside", ".git", ".obsidian/plugins", "/etc", ""] {
        let result = h
            .call(&access, "upload_link", json!({"folder":folder}))
            .await;
        assert_eq!(result["isError"], true, "{folder}: {result}");
    }
}

#[tokio::test]
async fn an_unknown_or_expired_upload_link_is_refused() {
    let h = harness_allowing(None);
    assert_eq!(
        h.get("/upload/not-a-link").await.status(),
        StatusCode::NOT_FOUND
    );
    let response = h.put("/upload/not-a-link/a.pdf", b"a").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!h.dir.path().join("raw/a.pdf").exists());

    let h = harness_allowing(Some(Duration::ZERO));
    let access = h.access().await;
    let path = h.upload_path(&access, json!({})).await;
    assert_eq!(h.get(&path).await.status(), StatusCode::NOT_FOUND);
    let response = h.put(&format!("{path}/a.pdf"), b"a").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!h.dir.path().join("raw/a.pdf").exists());
}

#[tokio::test]
async fn an_upload_larger_than_the_limit_is_refused() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let path = h.upload_path(&access, json!({})).await;
    let too_large = vec![0u8; wiki_llm_mcp::vault::MAX_FILE_BYTES as usize + 1];
    let response = h.put(&format!("{path}/huge.bin"), &too_large).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!h.dir.path().join("raw/huge.bin").exists());
}

// ---------------------------------------------------------------- rules

const NEW_RULES: &str = "# Wiki rules\n\nWrite every page in French.\n<b>bold</b>\n";

impl Harness {
    fn rules(&self) -> String {
        fs::read_to_string(self.dir.path().join(RULES_FILE)).unwrap()
    }

    fn last_author(&self) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(self.dir.path())
            .args(["log", "-1", "--format=%an"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// Proposes rules and returns the path of the review page.
    async fn propose(&self, access: &str, content: &str) -> String {
        let result = self
            .call(
                access,
                "propose_rules",
                json!({"reason":"the owner asked for French","content":content}),
            )
            .await;
        assert_ne!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let proposal: Value = serde_json::from_str(text).unwrap();
        let url = proposal["url"].as_str().unwrap();
        assert!(url.starts_with(&format!("{BASE}/rules/")), "{url}");
        url[BASE.len()..].to_string()
    }

    async fn instructions(&self, access: &str) -> String {
        let message = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}});
        let response = self.mcp(Some(access), message).await;
        let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
        answer["result"]["instructions"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[tokio::test]
async fn proposed_rules_change_nothing_until_the_owner_approves_with_the_secret() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let before = h.rules();
    let path = h.propose(&access, NEW_RULES).await;
    assert_eq!(h.rules(), before, "a proposal writes nothing");

    let response = h.get(&path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let page = body_text(response).await;
    assert!(page.contains("the owner asked for French"), "{page}");
    assert!(page.contains("+ Write every page in French."), "{page}");
    assert!(page.contains("&lt;b&gt;bold&lt;/b&gt;") && !page.contains("<b>bold"));

    // The link alone, which Claude knows, approves nothing.
    let response = h.post_form(&path, &[]).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = h.post_form(&path, &[("secret", "not the secret")]).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(body_text(response).await.contains("Wrong secret."));
    assert_eq!(h.rules(), before);

    let response = h.post_form(&path, &[("secret", SECRET)]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_text(response).await.contains("Rules approved"));
    assert_eq!(h.rules(), NEW_RULES);
    assert_ne!(h.last_author(), "Claude (wiki-llm-mcp)");
    // Applied at the next connection, without a restart.
    assert!(h
        .instructions(&access)
        .await
        .contains("Write every page in French."));

    // Approved once only.
    let response = h.post_form(&path, &[("secret", SECRET)]).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(h.get(&path).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_approval_never_overwrites_rules_the_owner_changed_since() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let path = h.propose(&access, NEW_RULES).await;
    let owner_version = "# Wiki rules\n\nThe owner's own edit.\n";
    fs::write(h.dir.path().join(RULES_FILE), owner_version).unwrap();

    let response = h.post_form(&path, &[("secret", SECRET)]).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(body_text(response)
        .await
        .contains("changed since this proposal"));
    assert_eq!(h.rules(), owner_version);
    assert_eq!(h.get(&path).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn wrong_secrets_on_the_rules_page_count_against_the_login_limit() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let path = h.propose(&access, NEW_RULES).await;
    for _ in 0..10 {
        let response = h.post_form(&path, &[("secret", "guess")]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = h.post_form(&path, &[("secret", SECRET)]).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let client = h.client().await;
    let response = h.submit_secret(&client, SECRET).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_ne!(h.rules(), NEW_RULES);
}

#[tokio::test]
async fn useless_or_oversized_rules_proposals_are_refused() {
    let h = harness_allowing(None);
    let access = h.access().await;
    let current = h.rules();
    let too_long = "x".repeat(16_001);
    let cases = [
        json!({"reason":"r","content":"  \n"}),
        json!({"reason":"r","content":current}),
        json!({"reason":"r","content":too_long}),
        json!({"reason":"  ","content":NEW_RULES}),
    ];
    for arguments in cases {
        let result = h.call(&access, "propose_rules", arguments).await;
        assert_eq!(result["isError"], true, "{result}");
    }
}

#[tokio::test]
async fn an_expired_rules_proposal_is_refused() {
    let h = harness_allowing(Some(Duration::ZERO));
    let access = h.access().await;
    let path = h.propose(&access, NEW_RULES).await;
    assert_eq!(h.get(&path).await.status(), StatusCode::NOT_FOUND);
    let response = h.post_form(&path, &[("secret", SECRET)]).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_ne!(h.rules(), NEW_RULES);
}

// ---------------------------------------------------------------- notes

const NOTES_KEY: &str = "0123456789abcdef0123456789abcdef-notes";

/// A server that accepts notes, and nothing else beyond the defaults.
fn harness_with_notes() -> Harness {
    let dir = tempdir().unwrap();
    init(dir.path()).unwrap();
    let vault = Vault::open(dir.path()).unwrap();
    let config = OAuthConfig {
        public_url: BASE.to_string(),
        secret: SECRET.to_string(),
        state_dir: state_dir(&vault).unwrap(),
        extra_redirects: vec![],
        lifetimes: Lifetimes::default(),
    };
    let allowed = Allowed {
        notes: Some(NotesAccess {
            key: NOTES_KEY.to_string(),
            folder: "raw/notes".to_string(),
        }),
        ..Allowed::default()
    };
    Harness {
        dir,
        app: build_app(vault, config, allowed).unwrap(),
    }
}

impl Harness {
    async fn post_note(&self, key: Option<&str>, body: impl Into<Body>) -> Response {
        let mut request = Request::post("/api/notes")
            .header(header::HOST, "wiki:8787")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(key) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        self.send(request.body(body.into()).unwrap()).await
    }

    fn commit_count(&self) -> usize {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(self.dir.path())
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }
}

/// Kept as text: a `Value` would sort the properties, whose order counts.
const A_NOTE: &str = r#"{
    "title": "Réunion avec Yoann",
    "content": "On attend janvier.",
    "date": "2026-12-02T23:40:00+01:00",
    "properties": {"type": "note", "source": "dodash", "cree": "2026-12-02T23:40:00+01:00"},
    "source": "dodash"
}"#;

fn a_note() -> Value {
    serde_json::from_str(A_NOTE).unwrap()
}

#[tokio::test]
async fn the_notes_route_exists_only_when_a_key_was_given() {
    let h = harness();
    let response = h.post_note(Some(NOTES_KEY), A_NOTE).await;
    // Like any unknown path, it falls under the OAuth guard.
    assert!(!response.status().is_success(), "{}", response.status());
    assert!(!h.dir.path().join("raw/notes").exists());
}

#[tokio::test]
async fn a_note_needs_the_key() {
    let h = harness_with_notes();
    let before = h.commit_count();
    for key in [None, Some("wrong"), Some(&NOTES_KEY[1..])] {
        let response = h.post_note(key, a_note().to_string()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{key:?}");
        assert!(!body_text(response).await.contains(NOTES_KEY));
    }
    // An OAuth access token is not the notes key either.
    let access = h.access().await;
    let response = h.post_note(Some(&access), a_note().to_string()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(h.commit_count(), before);
    assert!(!h.dir.path().join("raw/notes").exists());
}

#[tokio::test]
async fn a_note_becomes_a_new_page_committed_for_the_owner() {
    let h = harness_with_notes();
    let response = h.post_note(Some(NOTES_KEY), A_NOTE).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
    let path = "raw/notes/2026-12-02-2340-reunion-avec-yoann.md";
    assert_eq!(answer["path"], path);
    assert_eq!(answer["created"], true);
    assert!(answer["commit"].is_string(), "{answer}");
    assert_eq!(
        fs::read_to_string(h.dir.path().join(path)).unwrap(),
        "---\ntype: \"note\"\nsource: \"dodash\"\ncree: \"2026-12-02T23:40:00+01:00\"\n---\n\n\
         # Réunion avec Yoann\n\nOn attend janvier.\n"
    );
    assert_ne!(h.last_author(), "Claude (wiki-llm-mcp)");
    let index = fs::read_to_string(h.dir.path().join("WIKI-INDEX.md")).unwrap();
    assert!(
        index.contains("2026-12-02-2340-reunion-avec-yoann"),
        "{index}"
    );
}

#[tokio::test]
async fn the_same_note_sent_twice_is_written_once() {
    let h = harness_with_notes();
    let first = h.post_note(Some(NOTES_KEY), a_note().to_string()).await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let commits = h.commit_count();
    let again = h.post_note(Some(NOTES_KEY), a_note().to_string()).await;
    assert_eq!(again.status(), StatusCode::OK);
    let answer: Value = serde_json::from_str(&body_text(again).await).unwrap();
    assert_eq!(
        answer["path"],
        "raw/notes/2026-12-02-2340-reunion-avec-yoann.md"
    );
    assert_eq!(answer["created"], false);
    assert_eq!(h.commit_count(), commits);
}

#[tokio::test]
async fn a_different_note_with_the_same_name_gets_a_suffix() {
    let h = harness_with_notes();
    h.post_note(Some(NOTES_KEY), a_note().to_string()).await;
    let mut other = a_note();
    other["content"] = json!("Autre chose.");
    for expected in ["-2.md", "-3.md"] {
        let response = h.post_note(Some(NOTES_KEY), other.to_string()).await;
        if expected == "-3.md" {
            // Identical to the second one: found again, not a third file.
            assert_eq!(response.status(), StatusCode::OK);
            break;
        }
        assert_eq!(response.status(), StatusCode::CREATED);
        let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert!(
            answer["path"].as_str().unwrap().ends_with(expected),
            "{answer}"
        );
    }
    let mut third = a_note();
    third["content"] = json!("Encore autre chose.");
    let response = h.post_note(Some(NOTES_KEY), third.to_string()).await;
    let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
    assert_eq!(
        answer["path"],
        "raw/notes/2026-12-02-2340-reunion-avec-yoann-3.md"
    );
    // The first note is untouched.
    let first = fs::read_to_string(
        h.dir
            .path()
            .join("raw/notes/2026-12-02-2340-reunion-avec-yoann.md"),
    )
    .unwrap();
    assert!(first.contains("On attend janvier."));
}

#[tokio::test]
async fn invalid_notes_are_refused_and_write_nothing() {
    let h = harness_with_notes();
    let before = h.commit_count();
    let cases = [
        "not json".to_string(),
        json!({}).to_string(),
        json!({"content": "x", "path": "../../etc/passwd"}).to_string(),
        json!({"content": "x", "properties": {"Bad": "x"}}).to_string(),
        json!({"title": "a\nb", "content": "x"}).to_string(),
        json!({"content": "x", "date": "demain"}).to_string(),
    ];
    for case in cases {
        let response = h.post_note(Some(NOTES_KEY), case.clone()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{case}");
        let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert!(answer["error"].is_string(), "{answer}");
    }
    let huge = json!({"content": "x".repeat(2 * 1024 * 1024)}).to_string();
    let response = h.post_note(Some(NOTES_KEY), huge).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(h.commit_count(), before);
}

#[tokio::test]
async fn a_note_without_a_date_is_named_after_the_server_clock() {
    let h = harness_with_notes();
    let response = h
        .post_note(
            Some(NOTES_KEY),
            json!({"content": "Juste du texte"}).to_string(),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let answer: Value = serde_json::from_str(&body_text(response).await).unwrap();
    let path = answer["path"].as_str().unwrap();
    // raw/notes/YYYY-MM-DD-HHMM-note.md
    assert!(
        path.starts_with("raw/notes/20") && path.ends_with("-note.md"),
        "{path}"
    );
    assert_eq!(
        path.len(),
        "raw/notes/2026-12-02-2340-note.md".len(),
        "{path}"
    );
}
