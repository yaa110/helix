use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use helix_view::Document;
use serde::Deserialize;

use super::{http_agent, DependencySpec, DependencyVersionPlugin, FetchResult};

const GO_LIST_TIMEOUT: Duration = Duration::from_secs(20);
const PKG_GO_DEV_BASE_URL: &str = "https://pkg.go.dev";

pub(super) struct GoModPlugin;

impl DependencyVersionPlugin for GoModPlugin {
    fn id(&self) -> &'static str {
        "go-mod"
    }

    fn matches(&self, doc: &Document) -> bool {
        doc.language_name() == Some("gomod")
            || doc
                .path()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "go.mod")
    }

    fn parse_dependencies(&self, text: &str, _path: Option<&Path>) -> Vec<DependencySpec> {
        parse_requires(text)
    }

    fn hint_label(&self, declared_version: &str, latest_version: &str) -> String {
        hint_label(declared_version, latest_version)
    }

    fn fetch(
        &self,
        dir: Option<PathBuf>,
        modules: Vec<String>,
        skip_cli: bool,
    ) -> Pin<Box<dyn Future<Output = FetchResult> + Send + 'static>> {
        Box::pin(async move { fetch_versions(dir, modules, skip_cli).await })
    }
}

#[derive(Debug)]
enum GoListOutcome {
    Success(HashMap<String, String>),
    Missing,
    Failed,
}

async fn run_go_list_command(program: &Path, dir: &Path) -> GoListOutcome {
    let output = tokio::time::timeout(
        GO_LIST_TIMEOUT,
        tokio::process::Command::new(program)
            .args(["list", "-m", "-u", "-json", "all"])
            .current_dir(dir)
            .stdin(Stdio::null())
            .output(),
    )
    .await;

    match output {
        Ok(Ok(output)) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            GoListOutcome::Success(parse_go_list_versions(&stdout))
        }
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => GoListOutcome::Missing,
        Ok(Err(err)) => {
            log::debug!("failed to run go list in {}: {err}", dir.display());
            GoListOutcome::Failed
        }
        Ok(Ok(output)) => {
            log::debug!(
                "go list failed in {}: {}",
                dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            GoListOutcome::Failed
        }
        Err(_) => {
            log::debug!("go list timed out in {}", dir.display());
            GoListOutcome::Failed
        }
    }
}

fn fetch_pkg_go_dev_from(agent: &ureq::Agent, base_url: &str, module: &str) -> Option<String> {
    let url = format!("{}/v1/module/{}", base_url.trim_end_matches('/'), module);
    match agent.get(&url).call() {
        Ok(response) => response
            .into_string()
            .ok()
            .and_then(|body| parse_pkg_go_dev_version(&body)),
        Err(err) => {
            log::debug!("pkg.go.dev lookup failed for {module}: {err}");
            None
        }
    }
}

async fn fetch_versions(
    module_dir: Option<PathBuf>,
    modules: Vec<String>,
    skip_cli: bool,
) -> FetchResult {
    let mut results = HashMap::new();
    let mut cli_unavailable = skip_cli;

    if !cli_unavailable {
        if let Some(dir) = module_dir.as_deref() {
            match run_go_list_command(Path::new("go"), dir).await {
                GoListOutcome::Success(versions) => {
                    for module in &modules {
                        if let Some(latest) = versions.get(module) {
                            results.insert(module.clone(), Some(latest.clone()));
                        }
                    }
                }
                GoListOutcome::Missing => cli_unavailable = true,
                GoListOutcome::Failed => {}
            }
        }
    }

    let remaining: Vec<_> = modules
        .into_iter()
        .filter(|module| !results.contains_key(module))
        .collect();
    if !remaining.is_empty() {
        let agent = http_agent();
        let fetched: Vec<_> = stream::iter(remaining)
            .map(|module| {
                let agent = agent.clone();
                async move {
                    let lookup_module = module.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        fetch_pkg_go_dev_from(&agent, PKG_GO_DEV_BASE_URL, &lookup_module)
                    })
                    .await
                    .ok()
                    .flatten();
                    (module, result)
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for (module, latest) in fetched {
            results.insert(module, latest);
        }
    }

    FetchResult {
        versions: results,
        cli_unavailable,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RequireSpec {
    pub module: String,
    pub version: String,
    /// Character index immediately after the version token.
    pub hint_char_idx: usize,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    raw: &'a str,
    end: usize,
}

impl Token<'_> {
    fn unquoted(&self) -> String {
        let raw = self.raw;
        let bytes = raw.as_bytes();
        if bytes.len() >= 2
            && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
                || (bytes[0] == b'`' && bytes[bytes.len() - 1] == b'`'))
        {
            raw[1..raw.len() - 1].to_string()
        } else {
            raw.to_string()
        }
    }
}

/// Split a go.mod line into code and a trailing `//` comment. `//` inside a
/// quoted token is not treated as a comment.
fn split_code_comment(line: &str) -> (&str, &str) {
    let mut quote = None;
    let mut escaped = false;
    let mut chars = line.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if let Some(active_quote) = quote {
            if active_quote == '"' {
                if escaped {
                    escaped = false;
                    continue;
                }
                if ch == '\\' {
                    escaped = true;
                    continue;
                }
            }
            if ch == active_quote {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '`' => quote = Some(ch),
            '/' if matches!(chars.peek(), Some((_, '/'))) => {
                return (&line[..idx], &line[idx..]);
            }
            _ => {}
        }
    }
    (line, "")
}

fn tokenize(code: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let bytes = code.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        while idx < bytes.len() && (bytes[idx] as char).is_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let start = idx;
        if bytes[idx] == b'"' || bytes[idx] == b'`' {
            let quote = bytes[idx];
            idx += 1;
            let mut escaped = false;
            while idx < bytes.len() {
                let byte = bytes[idx];
                idx += 1;
                if quote == b'"' {
                    if escaped {
                        escaped = false;
                        continue;
                    }
                    if byte == b'\\' {
                        escaped = true;
                        continue;
                    }
                }
                if byte == quote {
                    break;
                }
            }
        } else {
            while idx < bytes.len() && !(bytes[idx] as char).is_whitespace() {
                idx += 1;
            }
        }
        tokens.push(Token {
            raw: &code[start..idx],
            end: idx,
        });
    }
    tokens
}

fn push_require(
    tokens: &[Token<'_>],
    line: &str,
    line_start_char: usize,
    out: &mut Vec<RequireSpec>,
) {
    let Some(module_token) = tokens.first() else {
        return;
    };
    let Some(version_token) = tokens.get(1) else {
        return;
    };
    let module = module_token.unquoted();
    let version = version_token.unquoted();
    if module.is_empty() || version.is_empty() {
        return;
    }
    let char_in_line = line[..version_token.end].chars().count();
    out.push(RequireSpec {
        module,
        version,
        hint_char_idx: line_start_char + char_in_line,
    });
}

pub(super) fn parse_requires(text: &str) -> Vec<DependencySpec> {
    let mut requires = Vec::new();
    let mut replaced = HashSet::new();
    let mut require_block = false;
    let mut replace_block = false;
    let mut line_start_char = 0;

    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (code, _comment) = split_code_comment(line);
        let tokens = tokenize(code);

        if tokens.is_empty() {
            line_start_char += raw_line.chars().count();
            continue;
        }

        let first = tokens[0].unquoted();
        if require_block {
            if first == ")" {
                require_block = false;
            } else {
                push_require(&tokens, line, line_start_char, &mut requires);
            }
        } else if replace_block {
            if first == ")" {
                replace_block = false;
            } else {
                replaced.insert(first);
            }
        } else {
            match tokens[0].raw {
                "require" => {
                    if tokens.get(1).is_some_and(|token| token.raw == "(") {
                        require_block = true;
                    } else {
                        push_require(&tokens[1..], line, line_start_char, &mut requires);
                    }
                }
                "replace" => {
                    if tokens.get(1).is_some_and(|token| token.raw == "(") {
                        replace_block = true;
                    } else if let Some(module) = tokens.get(1) {
                        replaced.insert(module.unquoted());
                    }
                }
                _ => {}
            }
        }

        line_start_char += raw_line.chars().count();
    }

    requires.retain(|require| !replaced.contains(&require.module));
    requires
        .into_iter()
        .map(|require| DependencySpec {
            name: require.module,
            version: require.version,
            hint_char_idx: require.hint_char_idx,
        })
        .collect()
}

pub(super) fn hint_label(declared_version: &str, latest_version: &str) -> String {
    if declared_version == latest_version {
        " ✓".to_string()
    } else {
        format!(" → {latest_version}")
    }
}

#[derive(Deserialize)]
struct GoListModule {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Version", default)]
    version: Option<String>,
    #[serde(rename = "Update", default)]
    update: Option<GoListUpdate>,
    #[serde(rename = "Main", default)]
    main: bool,
}

#[derive(Deserialize)]
struct GoListUpdate {
    #[serde(rename = "Version")]
    version: String,
}

pub(super) fn parse_go_list_versions(stdout: &str) -> HashMap<String, String> {
    let mut versions = HashMap::new();
    let stream = serde_json::Deserializer::from_str(stdout).into_iter::<GoListModule>();
    for item in stream {
        match item {
            Ok(module) => {
                if module.main {
                    continue;
                }
                if let Some(latest) = module
                    .update
                    .map(|update| update.version)
                    .or(module.version)
                {
                    versions.insert(module.path, latest);
                }
            }
            Err(err) => {
                log::debug!("failed to parse go list output: {err}");
                break;
            }
        }
    }
    versions
}

#[derive(Deserialize)]
struct PkgGoDevModule {
    #[serde(default)]
    version: String,
    #[serde(default)]
    retracted: bool,
}

pub(super) fn parse_pkg_go_dev_version(body: &str) -> Option<String> {
    let module: PkgGoDevModule = serde_json::from_str(body).ok()?;
    if module.retracted || module.version.is_empty() {
        None
    } else {
        Some(module.version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::version_hints::build_annotations;

    #[test]
    fn parses_block_requires_including_indirect() {
        let text = "\
module example.com/m

go 1.22

require (
\tgithub.com/stretchr/testify v1.8.0
\tgithub.com/davecgh/go-spew v1.1.1 // indirect
)
";
        let requires = parse_requires(text);
        assert_eq!(requires.len(), 2);
        assert_eq!(requires[0].name, "github.com/stretchr/testify");
        assert_eq!(requires[0].version, "v1.8.0");
        assert_eq!(
            requires[0].hint_char_idx,
            text.find("v1.8.0").unwrap() + "v1.8.0".len()
        );
        assert_eq!(requires[1].name, "github.com/davecgh/go-spew");
        assert_eq!(requires[1].version, "v1.1.1");
        assert_eq!(
            requires[1].hint_char_idx,
            text.find("v1.1.1").unwrap() + "v1.1.1".len()
        );
    }

    #[test]
    fn parses_single_line_requires_including_indirect_and_ignores_comments() {
        let text = "\
module example.com/m

require github.com/foo/bar v1.2.3
require github.com/foo/baz v1.0.0 // indirect
// require github.com/foo/comment v9.9.9
";
        let requires = parse_requires(text);
        assert_eq!(
            requires,
            vec![
                DependencySpec {
                    name: "github.com/foo/bar".into(),
                    version: "v1.2.3".into(),
                    hint_char_idx: text.find("v1.2.3").unwrap() + "v1.2.3".len(),
                },
                DependencySpec {
                    name: "github.com/foo/baz".into(),
                    version: "v1.0.0".into(),
                    hint_char_idx: text.find("v1.0.0").unwrap() + "v1.0.0".len(),
                },
            ]
        );
    }

    #[test]
    fn skips_replaced_modules_and_unquotes_tokens() {
        let text = "\
module example.com/m

require (
\t\"example.com/quoted\" \"v1.0.0\"
\texample.com/replaced v1.2.3
)

replace example.com/replaced => ../local
";
        let requires = parse_requires(text);
        assert_eq!(
            requires,
            vec![DependencySpec {
                name: "example.com/quoted".into(),
                version: "v1.0.0".into(),
                hint_char_idx: text.find("\"v1.0.0\"").unwrap() + "\"v1.0.0\"".len(),
            }]
        );
    }

    #[test]
    fn skips_replace_block_modules() {
        let text = "\
module example.com/m

require example.com/one v1.0.0
require example.com/two v1.0.0

replace (
\texample.com/one => ../one
)
";
        let requires = parse_requires(text);
        assert_eq!(requires.len(), 1);
        assert_eq!(requires[0].name, "example.com/two");
    }

    #[test]
    fn formats_exact_match_and_mismatched_hints() {
        assert_eq!(hint_label("v1.2.3", "v1.2.3"), " ✓");
        assert_eq!(hint_label("v1.2.3", "v1.2.4"), " → v1.2.4");
        assert_eq!(hint_label("v1.2.4", "v1.2.3"), " → v1.2.3");
        assert_eq!(hint_label("v1.13.1", "v1.13.0"), " → v1.13.0");
        assert_eq!(
            hint_label("v0.0.0-20230101000000-abcdefabcdef", "v1.0.0"),
            " → v1.0.0"
        );
        assert_eq!(
            hint_label("v2.0.0+incompatible", "v2.0.0+incompatible"),
            " ✓"
        );
        assert_eq!(hint_label("v1.2.3+meta", "v1.2.3"), " → v1.2.3");
        assert_eq!(hint_label("not-a-version", "not-a-version"), " ✓");
        assert_eq!(hint_label("not-a-version", "other"), " → other");
    }

    #[test]
    fn builds_annotations_only_for_known_latest_versions() {
        let requires = vec![
            DependencySpec {
                name: "example.com/a".into(),
                version: "v1.0.0".into(),
                hint_char_idx: 10,
            },
            DependencySpec {
                name: "example.com/b".into(),
                version: "v1.0.0".into(),
                hint_char_idx: 20,
            },
            DependencySpec {
                name: "example.com/c".into(),
                version: "v1.0.0".into(),
                hint_char_idx: 30,
            },
        ];
        let annotations = build_annotations(&GoModPlugin, &requires, |module| match module {
            "example.com/a" => Some("v1.0.0".into()),
            "example.com/b" => Some("v1.1.0".into()),
            _ => None,
        });
        assert_eq!(annotations.len(), 2);
        assert_eq!(annotations[0].char_idx, 10);
        assert_eq!(annotations[0].text, " ✓");
        assert_eq!(annotations[1].char_idx, 20);
        assert_eq!(annotations[1].text, " → v1.1.0");
    }

    #[test]
    fn parses_go_list_update_stream() {
        let stdout = r#"{
    "Path": "example.com/main",
    "Main": true
}
{
    "Path": "example.com/current",
    "Version": "v1.2.3"
}
{
    "Path": "example.com/outdated",
    "Version": "v1.2.3",
    "Update": {
        "Path": "example.com/outdated",
        "Version": "v1.5.0"
    }
}
"#;
        let versions = parse_go_list_versions(stdout);
        assert_eq!(
            versions.get("example.com/current").map(String::as_str),
            Some("v1.2.3")
        );
        assert_eq!(
            versions.get("example.com/outdated").map(String::as_str),
            Some("v1.5.0")
        );
        assert!(!versions.contains_key("example.com/main"));
    }

    #[test]
    fn parses_pkg_go_dev_response_and_skips_retracted() {
        let body = r#"{"path":"example.com/a","version":"v1.2.3","retracted":false}"#;
        assert_eq!(parse_pkg_go_dev_version(body).as_deref(), Some("v1.2.3"));
        let retracted = r#"{"path":"example.com/a","version":"v1.2.3","retracted":true}"#;
        assert_eq!(parse_pkg_go_dev_version(retracted), None);
        assert_eq!(parse_pkg_go_dev_version("not json"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn go_list_command_parses_update_stream() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("fake-go");
        std::fs::write(
            &script,
            "#!/bin/sh\ncat <<'EOF'\n{\"Path\":\"example.com/outdated\",\"Version\":\"v1.0.0\",\"Update\":{\"Version\":\"v1.2.0\"}}\nEOF\n",
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

        let GoListOutcome::Success(versions) = run_go_list_command(&script, dir.path()).await
        else {
            panic!("expected successful go list output");
        };
        assert_eq!(
            versions.get("example.com/outdated").map(String::as_str),
            Some("v1.2.0")
        );
        Ok(())
    }

    #[tokio::test]
    async fn go_list_missing_program_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = run_go_list_command(Path::new("/definitely/not/a/real/go"), dir.path()).await;
        assert!(matches!(outcome, GoListOutcome::Missing));
    }

    #[tokio::test]
    async fn go_http_lookup_returns_version() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = r#"{"path":"example.com/a","version":"v1.3.0","retracted":false}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let agent = http_agent();
        let version = fetch_pkg_go_dev_from(&agent, &format!("http://{addr}"), "example.com/a");
        handle.join().unwrap();
        assert_eq!(version.as_deref(), Some("v1.3.0"));
    }
}
