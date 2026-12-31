use std::ffi::OsString;
use std::time::Duration;

use helix_core::text_annotations::InlineAnnotation;
use helix_term::application::Application;

use super::*;

#[cfg(unix)]
static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(unix)]
struct PathGuard(Option<OsString>);

#[cfg(unix)]
impl PathGuard {
    fn prepend(dir: &std::path::Path) -> Self {
        use std::os::unix::ffi::OsStrExt;
        let old = std::env::var_os("PATH");
        let mut path = Vec::from(dir.as_os_str().as_bytes());
        if let Some(old) = &old {
            path.push(b':');
            path.extend_from_slice(old.as_bytes());
        }
        std::env::set_var("PATH", std::ffi::OsStr::from_bytes(&path));
        Self(old)
    }
}

#[cfg(unix)]
impl Drop for PathGuard {
    fn drop(&mut self) {
        match &self.0 {
            Some(old) => std::env::set_var("PATH", old),
            None => std::env::remove_var("PATH"),
        }
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn go_mod_dependencies_show_version_hints() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir()?;
    let go_mod = dir.path().join("go.mod");
    std::fs::write(
        &go_mod,
        "\
module example.com/app

go 1.22

require (
\texample.com/up-to-date v1.2.3
\texample.com/outdated v1.0.0
\texample.com/indirect v1.0.0 // indirect
)
",
    )?;

    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin)?;
    let fake_go = bin.join("go");
    std::fs::write(
        &fake_go,
        "\
#!/bin/sh
cat <<'GO_EOF'
{\"Path\":\"example.com/up-to-date\",\"Version\":\"v1.2.3\"}
{\"Path\":\"example.com/outdated\",\"Version\":\"v1.0.0\",\"Update\":{\"Path\":\"example.com/outdated\",\"Version\":\"v1.5.0\"}}
{\"Path\":\"example.com/indirect\",\"Version\":\"v1.0.0\",\"Update\":{\"Path\":\"example.com/indirect\",\"Version\":\"v9.9.9\"}}
GO_EOF
",
    )?;
    std::fs::set_permissions(&fake_go, std::fs::Permissions::from_mode(0o755))?;

    let _path_guard = PathGuard::prepend(&bin);
    let mut app = helpers::AppBuilder::new().build()?;
    app.editor
        .open(&go_mod, helix_view::editor::Action::Replace)?;

    let hints = wait_for_hints(&mut app, "go.mod").await?;
    assert_eq!(hints.len(), 3);
    assert_eq!(hints[0].text.to_string(), " ✓");
    assert_eq!(hints[1].text.to_string(), " → v1.5.0");
    assert_eq!(hints[2].text.to_string(), " → v9.9.9");

    let text = document_text(&app, &go_mod);
    let version_end = |module: &str, version: &str| {
        let module_start = text.find(module).unwrap();
        module_start + text[module_start..].find(version).unwrap() + version.len()
    };
    assert_eq!(
        hints[0].char_idx,
        version_end("example.com/up-to-date", "v1.2.3"),
        "up-to-date hint should be placed after the version"
    );
    assert_eq!(
        hints[1].char_idx,
        version_end("example.com/outdated", "v1.0.0"),
        "outdated hint should be placed after the version"
    );
    assert_eq!(
        hints[2].char_idx,
        version_end("example.com/indirect", "v1.0.0"),
        "indirect hint should be placed after the version"
    );
    app.close().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cargo_toml_dependencies_show_version_hints() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir()?;
    let cargo_toml = dir.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        "\
[package]
name = \"demo\"
version = \"0.1.0\"
edition = \"2021\"

[dependencies]
serde = \"1.0.228\"
tokio = { version = \"^1.40.0\", features = [\"full\"] }
anyhow = { version = \"1.0.0\" }
renamed = { package = \"regex\", version = \"1.10.0\" }
path-dep = { path = \"../local\" }
logs = \"1.17\"
old = \"1.17\"
partial = \"1.17\"
",
    )?;
    std::fs::write(
        dir.path().join("Cargo.lock"),
        r#"version = 3

[[package]]
name = "logs"
version = "1.17.1"

[[package]]
name = "old"
version = "1.17.0"
"#,
    )?;

    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin)?;
    let fake_cargo = bin.join("cargo");
    std::fs::write(
        &fake_cargo,
        r#"#!/bin/sh
for arg in "$@"; do dep="$arg"; done
case "$dep" in
  serde) echo 'serde = "1.0.230"' ;;
  tokio) echo 'tokio = "1.44.0"' ;;
  anyhow) echo 'anyhow = "1.0.0"' ;;
  regex) echo 'regex = "1.11.1"' ;;
  logs) echo 'logs = "1.17.1"' ;;
  old) echo 'old = "1.17.2"' ;;
  partial) echo 'partial = "1.17.0"' ;;
  *) exit 1 ;;
esac
"#,
    )?;
    std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))?;

    let _path_guard = PathGuard::prepend(&bin);
    let mut app = helpers::AppBuilder::new().build()?;
    app.editor
        .open(&cargo_toml, helix_view::editor::Action::Replace)?;

    let hints = wait_for_hints(&mut app, "Cargo.toml").await?;
    assert_eq!(hints.len(), 7);
    assert_eq!(hints[0].text.to_string(), " → 1.0.230");
    assert_eq!(hints[1].text.to_string(), " → 1.44.0");
    assert_eq!(hints[2].text.to_string(), " ✓");
    assert_eq!(hints[3].text.to_string(), " → 1.11.1");
    assert_eq!(hints[4].text.to_string(), " ✓");
    assert_eq!(hints[5].text.to_string(), " → 1.17.2");
    assert_eq!(hints[6].text.to_string(), " ✓");

    let text = document_text(&app, &cargo_toml);
    let version_end = |dependency: &str, version: &str| {
        let quoted = format!("\"{version}\"");
        let dep_start = text.find(dependency).unwrap();
        dep_start + text[dep_start..].find(&quoted).unwrap() + quoted.len()
    };
    assert_eq!(hints[0].char_idx, version_end("serde", "1.0.228"));
    assert_eq!(hints[1].char_idx, version_end("tokio", "^1.40.0"));
    assert_eq!(hints[2].char_idx, version_end("anyhow", "1.0.0"));
    assert_eq!(hints[3].char_idx, version_end("renamed", "1.10.0"));
    assert_eq!(hints[4].char_idx, version_end("logs", "1.17"));
    assert_eq!(hints[5].char_idx, version_end("old", "1.17"));
    assert_eq!(hints[6].char_idx, version_end("partial", "1.17"));
    app.close().await;
    Ok(())
}

#[cfg(unix)]
fn document_text(app: &Application, path: &std::path::Path) -> String {
    app.editor
        .documents()
        .find(|doc| doc.path() == Some(path))
        .unwrap()
        .text()
        .to_string()
}

#[cfg(unix)]
async fn wait_for_hints(
    app: &mut Application,
    file_name: &str,
) -> anyhow::Result<Vec<InlineAnnotation>> {
    let doc_path = app
        .editor
        .documents()
        .find(|doc| {
            doc.path()
                .and_then(|path| path.file_name())
                .is_some_and(|name| name == file_name)
        })
        .and_then(|doc| doc.path().map(ToOwned::to_owned))
        .ok_or_else(|| anyhow::anyhow!("{file_name} document not open"))?;

    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        helpers::send_keys(app, "").await?;
        let hints = app
            .editor
            .documents()
            .find(|doc| doc.path() == Some(doc_path.as_path()))
            .map(|doc| doc.dependency_hints.clone())
            .unwrap_or_default();
        if !hints.is_empty() {
            return Ok(hints);
        }
    }
    anyhow::bail!("timed out waiting for dependency hints for {file_name}")
}
