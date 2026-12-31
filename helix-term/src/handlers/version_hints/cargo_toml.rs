use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use helix_view::Document;
use serde::Deserialize;

use super::{http_agent, DependencySpec, DependencyVersionPlugin, FetchResult};

const CARGO_SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const CRATES_IO_BASE_URL: &str = "https://crates.io";

pub(super) struct CargoTomlPlugin;

impl DependencyVersionPlugin for CargoTomlPlugin {
    fn id(&self) -> &'static str {
        "cargo-toml"
    }

    fn matches(&self, doc: &Document) -> bool {
        doc.path()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "Cargo.toml")
    }

    fn parse_dependencies(&self, text: &str, path: Option<&Path>) -> Vec<DependencySpec> {
        parse_dependencies(text, path)
    }

    fn hint_label(&self, declared_version: &str, latest_version: &str) -> String {
        hint_label(declared_version, latest_version)
    }

    fn fetch(
        &self,
        dir: Option<PathBuf>,
        dependencies: Vec<String>,
        skip_cli: bool,
    ) -> Pin<Box<dyn Future<Output = FetchResult> + Send + 'static>> {
        Box::pin(async move {
            fetch_versions_with(
                Path::new("cargo"),
                CRATES_IO_BASE_URL,
                dir,
                dependencies,
                skip_cli,
            )
            .await
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Section {
    Other,
    DependencyTable,
    DependencySubtable(String),
}

fn is_dependency_table_name(segment: &str) -> bool {
    matches!(
        segment,
        "dependencies" | "dev-dependencies" | "build-dependencies"
    )
}

fn split_toml_comment(line: &str) -> (&str, &str) {
    let mut quote = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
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
            '"' | '\'' => quote = Some(ch),
            '#' => return (&line[..idx], &line[idx..]),
            _ => {}
        }
    }
    (line, "")
}

fn parse_toml_string(s: &str) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let quote = *bytes.first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut out = String::new();
    let mut idx = 1;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if quote == b'"' && byte == b'\\' {
            idx += 1;
            let escaped = *bytes.get(idx)? as char;
            out.push(match escaped {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                '\\' => '\\',
                '"' => '"',
                other => other,
            });
            idx += 1;
            continue;
        }
        if byte == quote {
            return Some((out, idx + 1));
        }
        let ch = s[idx..].chars().next()?;
        out.push(ch);
        idx += ch.len_utf8();
    }
    None
}

fn unquote_key(key: &str) -> String {
    let key = key.trim();
    if let Some((unquoted, consumed)) = parse_toml_string(key) {
        if consumed == key.len() {
            return unquoted;
        }
    }
    key.to_string()
}

fn split_key_path(path: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (idx, ch) in path.char_indices() {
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
            '"' | '\'' => quote = Some(ch),
            '.' => {
                segments.push(unquote_key(&path[start..idx]));
                start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(unquote_key(&path[start..]));
    segments
}

fn parse_section(header: &str) -> Section {
    if header.starts_with("[[") || !header.starts_with('[') || !header.ends_with(']') {
        return Section::Other;
    }
    let parts = split_key_path(&header[1..header.len() - 1]);
    let rest: &[String] = match parts.first().map(String::as_str) {
        Some("workspace") if parts.len() >= 2 => &parts[1..],
        Some("target") if parts.len() >= 3 => &parts[2..],
        _ => &parts[..],
    };
    match rest {
        [table] if is_dependency_table_name(table) => Section::DependencyTable,
        [table, name] if is_dependency_table_name(table) => {
            Section::DependencySubtable(name.clone())
        }
        _ => Section::Other,
    }
}

fn split_assignment(line: &str) -> Option<(&str, &str, usize)> {
    let mut quote = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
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
            '"' | '\'' => quote = Some(ch),
            '=' => {
                let key = line[..idx].trim();
                let value_part = &line[idx + 1..];
                let leading = value_part.len() - value_part.trim_start().len();
                let value_start = idx + 1 + leading;
                let value = line[value_start..].trim_end();
                if key.is_empty() || value.is_empty() {
                    return None;
                }
                return Some((key, value, value_start));
            }
            _ => {}
        }
    }
    None
}

fn parse_inline_table_at(
    line: &str,
    open_brace: usize,
) -> Option<(Option<String>, Option<String>, Option<usize>)> {
    let bytes = line.as_bytes();
    let mut idx = open_brace + 1;
    let mut quote = None;
    let mut escaped = false;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;

    while idx < bytes.len() {
        let byte = bytes[idx];
        if let Some(active_quote) = quote {
            if active_quote == b'"' {
                if escaped {
                    escaped = false;
                    idx += 1;
                    continue;
                }
                if byte == b'\\' {
                    escaped = true;
                    idx += 1;
                    continue;
                }
            }
            if byte == active_quote {
                quote = None;
            }
            idx += 1;
            continue;
        }

        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'{' => brace_depth += 1,
            b'}' if brace_depth == 0 && bracket_depth == 0 => {
                return parse_inline_fields(line, open_brace + 1, idx);
            }
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ => {}
        }
        idx += 1;
    }
    None
}

fn parse_inline_fields(
    line: &str,
    start: usize,
    field_end: usize,
) -> Option<(Option<String>, Option<String>, Option<usize>)> {
    let mut package = None;
    let mut version = None;
    let mut version_end = None;
    let mut cursor = start;
    let bytes = line.as_bytes();
    while cursor < field_end {
        // Find next top-level comma (or end) within the inline table.
        let start = cursor;
        let mut idx = cursor;
        let mut quote = None;
        let mut escaped = false;
        let mut brace_depth = 0usize;
        let mut bracket_depth = 0usize;
        while idx < field_end {
            let byte = bytes[idx];
            if let Some(active_quote) = quote {
                if active_quote == b'"' {
                    if escaped {
                        escaped = false;
                        idx += 1;
                        continue;
                    }
                    if byte == b'\\' {
                        escaped = true;
                        idx += 1;
                        continue;
                    }
                }
                if byte == active_quote {
                    quote = None;
                }
                idx += 1;
                continue;
            }
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'{' => brace_depth += 1,
                b'}' => brace_depth = brace_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b',' if brace_depth == 0 && bracket_depth == 0 => break,
                _ => {}
            }
            idx += 1;
        }
        let field = &line[start..idx];
        if let Some((key, value, value_start_rel)) = split_assignment(field) {
            let key = unquote_key(key);
            let value_start_abs = start + value_start_rel;
            if let Some((parsed, consumed)) = parse_toml_string(value) {
                if key == "package" {
                    package = Some(parsed);
                } else if key == "version" {
                    version = Some(parsed);
                    version_end = Some(value_start_abs + consumed);
                }
            }
        }
        if idx >= field_end {
            break;
        }
        cursor = idx + 1;
    }

    if package.is_some() || version.is_some() {
        Some((package, version, version_end))
    } else {
        None
    }
}

struct PendingSubtable {
    key: String,
    package: Option<String>,
    version: Option<(String, usize)>,
}

fn finish_subtable(pending: &mut Option<PendingSubtable>, out: &mut Vec<DependencySpec>) {
    if let Some(pending) = pending.take() {
        if let Some((version, hint_char_idx)) = pending.version {
            out.push(DependencySpec {
                name: pending.package.unwrap_or(pending.key),
                version,
                hint_char_idx,
            });
        }
    }
}

fn line_char_index(text: &str, byte_idx: usize) -> usize {
    text[..byte_idx].chars().count()
}

fn parse_manifest_dependencies(text: &str) -> Vec<DependencySpec> {
    let mut dependencies = Vec::new();
    let mut section = Section::Other;
    let mut pending = None;
    let mut line_start_char = 0;

    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (code, _comment) = split_toml_comment(line);
        let trimmed = code.trim();

        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            finish_subtable(&mut pending, &mut dependencies);
            section = parse_section(trimmed);
            if let Section::DependencySubtable(key) = &section {
                pending = Some(PendingSubtable {
                    key: key.clone(),
                    package: None,
                    version: None,
                });
            }
            line_start_char += raw_line.chars().count();
            continue;
        }

        if !trimmed.is_empty() {
            match &section {
                Section::DependencyTable => {
                    if let Some((key, value, value_start)) = split_assignment(code) {
                        let key = unquote_key(key);
                        if let Some((version, consumed)) = parse_toml_string(value) {
                            if !version.is_empty() {
                                let hint_char_idx =
                                    line_start_char + line_char_index(code, value_start + consumed);
                                dependencies.push(DependencySpec {
                                    name: key,
                                    version,
                                    hint_char_idx,
                                });
                            }
                        } else if value.starts_with('{') {
                            if let Some((package, version, version_end)) =
                                parse_inline_table_at(code, value_start)
                            {
                                if let (Some(version), Some(version_end)) = (version, version_end) {
                                    dependencies.push(DependencySpec {
                                        name: package.unwrap_or(key),
                                        version,
                                        hint_char_idx: line_start_char
                                            + line_char_index(code, version_end),
                                    });
                                }
                            }
                        }
                    }
                }
                Section::DependencySubtable(_) => {
                    if let Some(pending) = pending.as_mut() {
                        if let Some((key, value, value_start)) = split_assignment(code) {
                            let key = unquote_key(key);
                            if let Some((parsed, consumed)) = parse_toml_string(value) {
                                if key == "version" && !parsed.is_empty() {
                                    let hint_char_idx = line_start_char
                                        + line_char_index(code, value_start + consumed);
                                    pending.version = Some((parsed, hint_char_idx));
                                } else if key == "package" && !parsed.is_empty() {
                                    pending.package = Some(parsed);
                                }
                            }
                        }
                    }
                }
                Section::Other => {}
            }
        }

        line_start_char += raw_line.chars().count();
    }

    finish_subtable(&mut pending, &mut dependencies);
    dependencies.sort_by_key(|dependency| dependency.hint_char_idx);
    dependencies
}

pub(super) fn parse_dependencies(text: &str, path: Option<&Path>) -> Vec<DependencySpec> {
    let mut dependencies = parse_manifest_dependencies(text);
    if let Some(path) = path {
        apply_lockfile_versions(&mut dependencies, path);
    }
    dependencies
}

fn find_cargo_lock(manifest_path: &Path) -> Option<PathBuf> {
    let mut dir = manifest_path.parent()?;
    loop {
        let lock = dir.join("Cargo.lock");
        if lock.is_file() {
            return Some(lock);
        }
        if !dir.join("Cargo.toml").is_file() {
            break;
        }
        dir = dir.parent()?;
    }
    None
}

#[derive(Deserialize)]
struct CargoLock {
    #[serde(default)]
    package: Vec<CargoLockPackage>,
}

#[derive(Deserialize)]
struct CargoLockPackage {
    name: String,
    version: String,
}

fn load_lock_versions(manifest_path: &Path) -> HashMap<String, Vec<semver::Version>> {
    let Some(lock_path) = find_cargo_lock(manifest_path) else {
        return HashMap::new();
    };
    let contents = match std::fs::read_to_string(&lock_path) {
        Ok(contents) => contents,
        Err(err) => {
            log::debug!("failed to read {}: {err}", lock_path.display());
            return HashMap::new();
        }
    };
    let lock: CargoLock = match toml::from_str(&contents) {
        Ok(lock) => lock,
        Err(err) => {
            log::debug!("failed to parse {}: {err}", lock_path.display());
            return HashMap::new();
        }
    };
    let mut versions: HashMap<String, Vec<semver::Version>> = HashMap::new();
    for package in lock.package {
        if let Ok(version) = semver::Version::parse(&package.version) {
            versions.entry(package.name).or_default().push(version);
        }
    }
    versions
}

fn apply_lockfile_versions(dependencies: &mut [DependencySpec], manifest_path: &Path) {
    let lock_versions = load_lock_versions(manifest_path);
    if lock_versions.is_empty() {
        return;
    }
    for dependency in dependencies {
        let Some(versions) = lock_versions.get(&dependency.name) else {
            continue;
        };
        let resolved = match semver::VersionReq::parse(dependency.version.trim()) {
            Ok(requirement) => versions
                .iter()
                .filter(|version| requirement.matches(version))
                .max()
                .cloned(),
            Err(_) => versions
                .iter()
                .find(|version| version.to_string() == dependency.version.trim())
                .cloned(),
        };
        if let Some(resolved) = resolved {
            dependency.version = resolved.to_string();
        }
    }
}

fn parse_loose_version(version: &str) -> Option<semver::Version> {
    let version = version.trim().trim_start_matches(['^', '=', '~']).trim();
    if let Ok(version) = semver::Version::parse(version) {
        return Some(version);
    }
    if version.is_empty() || version.contains(|ch: char| !(ch.is_ascii_digit() || ch == '.')) {
        return None;
    }
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(part) => part.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(semver::Version::new(major, minor, patch))
}

fn versions_match(declared_version: &str, latest_version: &str) -> bool {
    if declared_version.trim() == latest_version {
        return true;
    }
    match (
        parse_loose_version(declared_version),
        semver::Version::parse(latest_version),
    ) {
        (Some(declared), Ok(latest)) => declared == latest,
        _ => false,
    }
}

pub(super) fn hint_label(declared_version: &str, latest_version: &str) -> String {
    if versions_match(declared_version, latest_version) {
        " ✓".to_string()
    } else {
        format!(" → {latest_version}")
    }
}

#[derive(Debug, Deserialize)]
struct CratesIoResponse {
    #[serde(rename = "crate")]
    krate: CratesIoInfo,
}

#[derive(Debug, Deserialize)]
struct CratesIoInfo {
    #[serde(default)]
    max_stable_version: Option<String>,
    #[serde(default)]
    max_version: Option<String>,
    #[serde(default)]
    newest_version: Option<String>,
}

pub(super) fn parse_crates_io_version(body: &str) -> Option<String> {
    let response: CratesIoResponse = serde_json::from_str(body).ok()?;
    response
        .krate
        .max_stable_version
        .filter(|version| !version.is_empty())
        .or_else(|| {
            response
                .krate
                .max_version
                .filter(|version| !version.is_empty())
        })
        .or_else(|| {
            response
                .krate
                .newest_version
                .filter(|version| !version.is_empty())
        })
}

fn parse_cargo_search_version(stdout: &str, dependency: &str) -> Option<String> {
    for line in stdout.lines() {
        let Some((name, rest)) = line.split_once('=') else {
            continue;
        };
        if name.trim() != dependency {
            continue;
        }
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else {
            continue;
        };
        let version = &rest[..end];
        if !version.is_empty() {
            return Some(version.to_string());
        }
    }
    None
}

fn fetch_crates_io_from(agent: &ureq::Agent, base_url: &str, dependency: &str) -> Option<String> {
    let url = format!(
        "{}/api/v1/crates/{}",
        base_url.trim_end_matches('/'),
        dependency
    );
    match agent.get(&url).call() {
        Ok(response) => response
            .into_string()
            .ok()
            .and_then(|body| parse_crates_io_version(&body)),
        Err(err) => {
            log::debug!("crates.io lookup failed for {dependency}: {err}");
            None
        }
    }
}

enum CargoSearchOutcome {
    Success(String),
    Missing,
    Failed,
}

async fn run_cargo_search_command(
    program: &Path,
    dir: Option<&Path>,
    dependency: &str,
) -> CargoSearchOutcome {
    let mut command = tokio::process::Command::new(program);
    command
        .args(["search", "--quiet", "--limit", "1", dependency])
        .stdin(Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = tokio::time::timeout(CARGO_SEARCH_TIMEOUT, command.output()).await;
    match output {
        Ok(Ok(output)) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            match parse_cargo_search_version(&stdout, dependency) {
                Some(version) => CargoSearchOutcome::Success(version),
                None => CargoSearchOutcome::Failed,
            }
        }
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => CargoSearchOutcome::Missing,
        Ok(Err(err)) => {
            log::debug!("failed to run cargo search for {dependency}: {err}");
            CargoSearchOutcome::Failed
        }
        Ok(Ok(output)) => {
            log::debug!(
                "cargo search failed for {dependency}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            CargoSearchOutcome::Failed
        }
        Err(_) => {
            log::debug!("cargo search timed out for {dependency}");
            CargoSearchOutcome::Failed
        }
    }
}

async fn fetch_versions_with(
    program: &Path,
    base_url: &str,
    dir: Option<PathBuf>,
    dependencies: Vec<String>,
    skip_cli: bool,
) -> FetchResult {
    let mut results = HashMap::new();
    let mut cli_unavailable = skip_cli;

    if !cli_unavailable {
        let fetched: Vec<_> = stream::iter(dependencies.clone())
            .map(|dependency| {
                let dir = dir.clone();
                async move {
                    let outcome =
                        run_cargo_search_command(program, dir.as_deref(), &dependency).await;
                    (dependency, outcome)
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;

        for (dependency, outcome) in fetched {
            match outcome {
                CargoSearchOutcome::Success(version) => {
                    results.insert(dependency, Some(version));
                }
                CargoSearchOutcome::Missing => cli_unavailable = true,
                CargoSearchOutcome::Failed => {}
            }
        }
    }

    let remaining: Vec<_> = dependencies
        .into_iter()
        .filter(|dependency| !results.contains_key(dependency))
        .collect();
    if !remaining.is_empty() {
        let agent = http_agent();
        let base_url = base_url.to_string();
        let fetched: Vec<_> = stream::iter(remaining)
            .map(|dependency| {
                let agent = agent.clone();
                let base_url = base_url.clone();
                async move {
                    let lookup_dependency = dependency.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        fetch_crates_io_from(&agent, &base_url, &lookup_dependency)
                    })
                    .await
                    .ok()
                    .flatten();
                    (dependency, result)
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for (dependency, latest) in fetched {
            results.insert(dependency, latest);
        }
    }

    FetchResult {
        versions: results,
        cli_unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dependency_tables_inline_tables_renames_and_subtables() {
        let text = r#"
[package]
name = "demo"
version = "0.1.0"

[dependencies]
serde = "1.0.228"
tokio = { version = "^1.40.0", features = ["full"] }
renamed = { package = "regex", version = "1.10.0" }
path-dep = { path = "../path" }
workspace-dep = { workspace = true }

[dev-dependencies]
tempfile = '3.10.0'

[build-dependencies]
cc = { version = "=1.0.80" }

[target.'cfg(unix)'.dependencies]
libc = "0.2.155"

[workspace.dependencies]
anyhow = "1.0.80"

[dependencies.actix-web]
package = "actix-web"
version = "4.9.0"

[dependencies.serde_json]
version = "1.0.120"
"#;
        let deps = parse_dependencies(text, None);
        let tuples: Vec<_> = deps
            .iter()
            .map(|dep| (dep.name.as_str(), dep.version.as_str()))
            .collect();
        assert_eq!(
            tuples,
            vec![
                ("serde", "1.0.228"),
                ("tokio", "^1.40.0"),
                ("regex", "1.10.0"),
                ("tempfile", "3.10.0"),
                ("cc", "=1.0.80"),
                ("libc", "0.2.155"),
                ("anyhow", "1.0.80"),
                ("actix-web", "4.9.0"),
                ("serde_json", "1.0.120"),
            ]
        );

        let serde_end = text.find("\"1.0.228\"").unwrap() + "\"1.0.228\"".len();
        let tokio_end = text.find("\"^1.40.0\"").unwrap() + "\"^1.40.0\"".len();
        let tempfile_end = text.find("'3.10.0'").unwrap() + "'3.10.0'".len();
        let serde_json_end = text.find("\"1.0.120\"").unwrap() + "\"1.0.120\"".len();
        assert_eq!(deps[0].hint_char_idx, serde_end);
        assert_eq!(deps[1].hint_char_idx, tokio_end);
        assert_eq!(deps[3].hint_char_idx, tempfile_end);
        assert_eq!(deps[8].hint_char_idx, serde_json_end);
    }

    #[test]
    fn formats_exact_and_requirement_versions() {
        assert_eq!(hint_label("1.0.228", "1.0.228"), " ✓");
        assert_eq!(hint_label("^1.0.228", "1.0.228"), " ✓");
        assert_eq!(hint_label("=1.2.3", "1.2.3"), " ✓");
        assert_eq!(hint_label("~1.2.3", "1.2.3"), " ✓");
        assert_eq!(hint_label("1.0.228", "1.0.230"), " → 1.0.230");
        assert_eq!(hint_label("1.0.231", "1.0.230"), " → 1.0.230");
        assert_eq!(hint_label("1.0", "1.0.230"), " → 1.0.230");
        assert_eq!(hint_label("*", "1.0.230"), " → 1.0.230");
    }

    #[test]
    fn normalizes_partial_versions() {
        assert_eq!(hint_label("1.17", "1.17.0"), " ✓");
        assert_eq!(hint_label("^1.17", "1.17.0"), " ✓");
        assert_eq!(hint_label("1", "1.0.0"), " ✓");
        assert_eq!(hint_label("1.17", "1.17.2"), " → 1.17.2");
    }

    #[test]
    fn resolves_versions_from_cargo_lock() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("Cargo.toml");
        std::fs::write(
            &manifest,
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nfoo = \"1.17\"\nbar = \"1\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Cargo.lock"),
            r#"version = 3

[[package]]
name = "foo"
version = "1.17.2"

[[package]]
name = "bar"
version = "2.0.0"

[[package]]
name = "bar"
version = "1.5.0"
"#,
        )
        .unwrap();

        let text = std::fs::read_to_string(&manifest).unwrap();
        let deps = parse_dependencies(&text, Some(&manifest));
        let resolved: Vec<_> = deps
            .iter()
            .map(|dep| (dep.name.as_str(), dep.version.as_str()))
            .collect();
        assert_eq!(resolved, vec![("foo", "1.17.2"), ("bar", "1.5.0")]);
        assert_eq!(hint_label(&deps[0].version, "1.17.2"), " ✓");
        assert_eq!(hint_label(&deps[0].version, "1.17.3"), " → 1.17.3");
    }

    #[test]
    fn parses_crates_io_versions_preferring_stable() {
        let body = r#"{"crate":{"max_stable_version":"1.0.230","max_version":"1.1.0-beta.1","newest_version":"1.1.0-beta.1"}}"#;
        assert_eq!(parse_crates_io_version(body).as_deref(), Some("1.0.230"));

        let prerelease_only = r#"{"crate":{"max_stable_version":null,"max_version":"1.1.0-beta.1","newest_version":"1.1.0-beta.1"}}"#;
        assert_eq!(
            parse_crates_io_version(prerelease_only).as_deref(),
            Some("1.1.0-beta.1")
        );
        assert_eq!(parse_crates_io_version("not json"), None);
    }

    #[test]
    fn parses_cargo_search_output() {
        let stdout = "serde = \"1.0.230\"    # Serialization framework\n... and 1 more crate\n";
        assert_eq!(
            parse_cargo_search_version(stdout, "serde").as_deref(),
            Some("1.0.230")
        );
        assert_eq!(parse_cargo_search_version(stdout, "serde_json"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cargo_search_command_extracts_latest_version() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("fake-cargo");
        std::fs::write(
            &script,
            "#!/bin/sh\nfor arg in \"$@\"; do dep=\"$arg\"; done\ncase \"$dep\" in\n  serde) echo 'serde = \"1.0.230\"' ;;\n  *) exit 1 ;;\nesac\n",
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

        let CargoSearchOutcome::Success(version) =
            run_cargo_search_command(&script, Some(dir.path()), "serde").await
        else {
            panic!("expected successful cargo search output");
        };
        assert_eq!(version, "1.0.230");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn crates_io_http_fallback_works_when_cargo_is_missing() -> anyhow::Result<()> {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = r#"{"crate":{"max_stable_version":"1.0.230","max_version":"1.0.230"}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let result = fetch_versions_with(
            Path::new("/definitely/not/a/real/cargo"),
            &format!("http://{addr}"),
            None,
            vec!["serde".into()],
            false,
        )
        .await;
        handle.join().unwrap();
        assert!(result.cli_unavailable);
        assert_eq!(
            result.versions.get("serde").and_then(|v| v.as_deref()),
            Some("1.0.230")
        );
        Ok(())
    }
}
