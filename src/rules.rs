//! Proposed rules. The rules file is what the server tells the LLM at every
//! connection, so the LLM may never write it: a source with hidden
//! instructions could otherwise make it rewrite its own rules. It can only
//! propose a new version. The owner reviews the difference on a short-lived
//! page and approves it with the server secret, which the LLM never sees.
//! Remote mode only, and only when the owner allowed it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use axum::extract::{Form, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::apply::{current_rules, replace_rules};
use crate::init::RULES_FILE;
use crate::oauth::{escape, random_token, OwnerRefusal, SharedOAuth};
use crate::vault::{revision, Vault};

pub const PROPOSAL_LIFETIME: Duration = Duration::from_secs(30 * 60);
/// What the server passes on to the LLM; longer rules would be cut short.
pub const MAX_RULES_CHARS: usize = 16_000;
const MAX_REASON_CHARS: usize = 500;
const MAX_OPEN_PROPOSALS: usize = 8;
/// Unchanged lines shown around each change; longer runs are folded.
const CONTEXT_LINES: usize = 3;

struct Proposal {
    content: String,
    reason: String,
    /// Revision of the rules the proposal was made against.
    base: String,
    expires: Instant,
}

struct Inner {
    vault: Vault,
    oauth: SharedOAuth,
    public_url: String,
    lifetime: Duration,
    /// Keyed by the hash of the token. Kept in memory only: a restart drops
    /// every proposal.
    proposals: Mutex<HashMap<[u8; 32], Proposal>>,
}

#[derive(Clone)]
pub struct Rules(Arc<Inner>);

#[derive(Debug, Serialize)]
pub struct RulesProposal {
    /// Page where the owner reviews and approves the new rules.
    pub url: String,
    pub expires_in_minutes: u64,
    pub lines_added: usize,
    pub lines_removed: usize,
}

/// Never prints the links: whoever holds one can see the proposal.
impl std::fmt::Debug for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Rules")
    }
}

fn key(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Rules {
    pub fn new(vault: Vault, oauth: SharedOAuth, public_url: &str) -> Self {
        Self::with_lifetime(vault, oauth, public_url, PROPOSAL_LIFETIME)
    }

    pub fn with_lifetime(
        vault: Vault,
        oauth: SharedOAuth,
        public_url: &str,
        lifetime: Duration,
    ) -> Self {
        Self(Arc::new(Inner {
            vault,
            oauth,
            public_url: public_url.trim_end_matches('/').to_string(),
            lifetime,
            proposals: Mutex::new(HashMap::new()),
        }))
    }

    fn proposals(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], Proposal>> {
        self.0.proposals.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a proposal and returns the link the owner approves it from.
    /// Nothing is written to the vault.
    pub fn propose(&self, content: &str, reason: &str) -> Result<RulesProposal> {
        let reason = one_line(reason);
        if reason.is_empty() {
            bail!("a reason is required: the owner reads it before approving");
        }
        let reason: String = reason.chars().take(MAX_REASON_CHARS).collect();
        if content.trim().is_empty() {
            bail!("the new rules are empty: send the complete content of {RULES_FILE}");
        }
        if content.chars().count() > MAX_RULES_CHARS {
            bail!("the new rules are too long (limit: {MAX_RULES_CHARS} characters)");
        }
        let current = current_rules(&self.0.vault);
        if content == current {
            bail!("these are the current rules: there is nothing to approve");
        }
        let changes = diff(&current, content);
        let token = random_token()?;
        let now = Instant::now();
        let mut proposals = self.proposals();
        proposals.retain(|_, p| p.expires > now);
        if proposals.len() >= MAX_OPEN_PROPOSALS {
            bail!("too many proposals are waiting: wait for one to expire");
        }
        proposals.insert(
            key(&token),
            Proposal {
                content: content.to_string(),
                reason,
                base: revision(&current),
                expires: now + self.0.lifetime,
            },
        );
        Ok(RulesProposal {
            url: format!("{}/rules/{token}", self.0.public_url),
            expires_in_minutes: self.0.lifetime.as_secs() / 60,
            lines_added: changes.iter().filter(|l| l.kind == Kind::Added).count(),
            lines_removed: changes.iter().filter(|l| l.kind == Kind::Removed).count(),
        })
    }

    /// A copy of a proposal that is still open.
    fn get(&self, token: &str) -> Option<(String, String, String)> {
        let proposals = self.proposals();
        let p = proposals.get(&key(token))?;
        (p.expires > Instant::now()).then(|| (p.content.clone(), p.reason.clone(), p.base.clone()))
    }

    fn remove(&self, token: &str) {
        self.proposals().remove(&key(token));
    }
}

// ----------------------------------------------------------------------- diff

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Same,
    Added,
    Removed,
}

struct Line<'a> {
    kind: Kind,
    text: &'a str,
}

/// Line diff by longest common subsequence. The rules are short (see
/// `MAX_RULES_CHARS`), so the quadratic table stays small.
fn diff<'a>(old: &'a str, new: &'a str) -> Vec<Line<'a>> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    // lcs[i][j]: length of the common subsequence of a[i..] and b[j..].
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::with_capacity(n.max(m));
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            out.push(Line {
                kind: Kind::Same,
                text: a[i],
            });
            i += 1;
            j += 1;
        } else if i < n && (j == m || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(Line {
                kind: Kind::Removed,
                text: a[i],
            });
            i += 1;
        } else {
            out.push(Line {
                kind: Kind::Added,
                text: b[j],
            });
            j += 1;
        }
    }
    out
}

/// The diff as HTML rows, unchanged runs folded down to their context.
fn render_diff(lines: &[Line]) -> String {
    let near_change = |index: usize| {
        let from = index.saturating_sub(CONTEXT_LINES);
        let to = (index + CONTEXT_LINES + 1).min(lines.len());
        lines[from..to].iter().any(|l| l.kind != Kind::Same)
    };
    let mut out = String::new();
    let mut folded = 0;
    for (index, line) in lines.iter().enumerate() {
        if line.kind == Kind::Same && !near_change(index) {
            folded += 1;
            continue;
        }
        if folded > 0 {
            out.push_str(&format!(
                "<div class=\"fold\">… {folded} unchanged line(s)</div>"
            ));
            folded = 0;
        }
        let (class, sign) = match line.kind {
            Kind::Same => ("same", " "),
            Kind::Added => ("add", "+"),
            Kind::Removed => ("del", "-"),
        };
        out.push_str(&format!(
            "<div class=\"{class}\">{sign} {}</div>",
            escape(line.text)
        ));
    }
    if folded > 0 {
        out.push_str(&format!(
            "<div class=\"fold\">… {folded} unchanged line(s)</div>"
        ));
    }
    out
}

// ---------------------------------------------------------------------- pages

#[derive(Debug, Deserialize)]
pub struct ApproveForm {
    secret: Option<String>,
}

fn review_page(token: &str, content: &str, reason: &str, current: &str, note: &str) -> String {
    let note = if note.is_empty() {
        String::new()
    } else {
        format!("<p class=\"note\">{}</p>", escape(note))
    };
    format!(
        "<h1>New rules for the wiki</h1>\
         <p>Claude proposes to change <code>{RULES_FILE}</code>, the rules it is given at \
         every connection. Approve only if you asked for this change and agree with every \
         line below.</p>\
         <p><strong>Reason given:</strong> {reason}</p>\
         <pre class=\"diff\">{diff}</pre>{note}\
         <form method=\"post\" action=\"/rules/{token}\">\
         <label>Server secret<input type=\"password\" name=\"secret\" required autofocus \
         autocomplete=\"off\"></label>\
         <button type=\"submit\">Approve these rules</button></form>\
         <p class=\"hint\">To refuse, close this page: the proposal expires on its own.</p>",
        reason = escape(reason),
        diff = render_diff(&diff(current, content)),
        token = escape(token),
    )
}

/// `GET /rules/{token}`: the proposal, as a difference with the current rules.
pub async fn page(State(rules): State<Rules>, Path(token): Path<String>) -> Response {
    let Some((content, reason, _)) = rules.get(&token) else {
        return gone();
    };
    let vault = rules.0.vault.clone();
    let current = tokio::task::spawn_blocking(move || current_rules(&vault))
        .await
        .unwrap_or_default();
    html(
        StatusCode::OK,
        review_page(&token, &content, &reason, &current, ""),
    )
}

/// `POST /rules/{token}`: the owner approves with the server secret.
pub async fn approve(
    State(rules): State<Rules>,
    Path(token): Path<String>,
    Form(form): Form<ApproveForm>,
) -> Response {
    let Some((content, reason, base)) = rules.get(&token) else {
        return gone();
    };
    match rules
        .0
        .oauth
        .check_owner(form.secret.as_deref().unwrap_or(""))
    {
        Ok(()) => {}
        Err(OwnerRefusal::Blocked) => {
            return message_page(
                StatusCode::TOO_MANY_REQUESTS,
                "Not approved",
                OwnerRefusal::BLOCKED_MESSAGE,
            )
        }
        Err(OwnerRefusal::WrongSecret) => {
            let vault = rules.0.vault.clone();
            let current = tokio::task::spawn_blocking(move || current_rules(&vault))
                .await
                .unwrap_or_default();
            let page = review_page(&token, &content, &reason, &current, "Wrong secret.");
            return html(StatusCode::UNAUTHORIZED, page);
        }
    }
    // One answer per proposal, whatever it is: a stale one cannot be retried.
    rules.remove(&token);
    let vault = rules.0.vault.clone();
    let written = tokio::task::spawn_blocking(move || replace_rules(&vault, &content, &base)).await;
    match written {
        Ok(Ok(report)) => {
            let mut text = match &report.commit {
                Some(commit) => format!("{RULES_FILE} was updated in commit {commit}."),
                None => format!("{RULES_FILE} already had this content."),
            };
            text.push_str(" Claude follows the new rules from its next conversation.");
            if !report.warnings.is_empty() {
                text.push_str(&format!(" Note: {}", report.warnings.join(" ")));
            }
            message_page(StatusCode::OK, "Rules approved", &text)
        }
        Ok(Err(error)) => message_page(StatusCode::CONFLICT, "Not approved", &error.to_string()),
        Err(error) => message_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Not approved",
            &error.to_string(),
        ),
    }
}

fn gone() -> Response {
    message_page(
        StatusCode::NOT_FOUND,
        "Proposal not valid any more",
        "Proposals are short-lived and can be approved only once: ask Claude for a new one.",
    )
}

fn message_page(status: StatusCode, title: &str, text: &str) -> Response {
    html(
        status,
        format!("<h1>{}</h1><p>{}</p>", escape(title), escape(text)),
    )
}

fn html(status: StatusCode, body: String) -> Response {
    let page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>wiki-llm-mcp</title><style>body{{font:16px system-ui;max-width:46em;\
         margin:3em auto;padding:0 1em}}input,button{{font:inherit;width:100%;padding:.6em;\
         margin-top:.6em;box-sizing:border-box}}.diff{{font:13px ui-monospace,monospace;\
         white-space:pre-wrap;border:1px solid #ccc;padding:.5em;overflow-wrap:anywhere}}\
         .add{{background:#e6ffec}}.del{{background:#ffebe9}}.fold{{color:#888}}\
         .note{{color:#a33}}.hint{{color:#666;font-size:.9em}}</style></head>\
         <body>{body}</body></html>"
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
                 base-uri 'none'; frame-ancestors 'none'",
            ),
        ],
        page,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signs(old: &str, new: &str) -> String {
        diff(old, new)
            .iter()
            .map(|l| match l.kind {
                Kind::Same => format!(" {}", l.text),
                Kind::Added => format!("+{}", l.text),
                Kind::Removed => format!("-{}", l.text),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn diff_keeps_common_lines_and_marks_the_rest() {
        assert_eq!(signs("a\nb\nc", "a\nx\nc"), " a\n-b\n+x\n c");
        assert_eq!(signs("", "a"), "+a");
        assert_eq!(signs("a", ""), "-a");
        assert_eq!(signs("a\nb", "a\nb\nc"), " a\n b\n+c");
    }

    #[test]
    fn long_unchanged_runs_are_folded_and_text_is_escaped() {
        let old: String = (0..20).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 10\n", "<script>x</script>\n");
        let html = render_diff(&diff(&old, &new));
        assert!(html.contains("… 7 unchanged line(s)"), "{html}");
        assert!(html.contains("… 6 unchanged line(s)"), "{html}");
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("line 7") && !html.contains("line 6<"));
    }
}
