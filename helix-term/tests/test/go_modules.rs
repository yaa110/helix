use std::ffi::OsString;
use std::time::Duration;

use helix_term::application::Application;

use super::*;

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
async fn go_mod_direct_dependencies_show_version_hints() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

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
cat <<'EOF'
{\"Path\":\"example.com/up-to-date\",\"Version\":\"v1.2.3\"}
{\"Path\":\"example.com/outdated\",\"Version\":\"v1.0.0\",\"Update\":{\"Path\":\"example.com/outdated\",\"Version\":\"v1.5.0\"}}
{\"Path\":\"example.com/indirect\",\"Version\":\"v1.0.0\",\"Update\":{\"Path\":\"example.com/indirect\",\"Version\":\"v9.9.9\"}}
EOF
",
    )?;
    std::fs::set_permissions(&fake_go, std::fs::Permissions::from_mode(0o755))?;

    let _path_guard = PathGuard::prepend(&bin);
    let mut app = helpers::AppBuilder::new().build()?;
    app.editor
        .open(&go_mod, helix_view::editor::Action::Replace)?;

    let hints = wait_for_hints(&mut app).await?;
    assert_eq!(hints.len(), 3);
    assert_eq!(hints[0].text.to_string(), " ✓");
    assert_eq!(hints[1].text.to_string(), " → v1.5.0");
    assert_eq!(hints[2].text.to_string(), " → v9.9.9");

    let text = app
        .editor
        .documents()
        .find(|doc| doc.path() == Some(go_mod.as_path()))
        .unwrap()
        .text()
        .to_string();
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
async fn wait_for_hints(
    app: &mut Application,
) -> anyhow::Result<Vec<helix_core::text_annotations::InlineAnnotation>> {
    let doc_path = app
        .editor
        .documents()
        .find(|doc| doc.path().is_some_and(|path| path.ends_with("go.mod")))
        .and_then(|doc| doc.path().map(ToOwned::to_owned))
        .ok_or_else(|| anyhow::anyhow!("go.mod document not open"))?;

    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        helpers::send_keys(app, "").await?;
        let hints = app
            .editor
            .documents()
            .find(|doc| doc.path() == Some(doc_path.as_path()))
            .map(|doc| doc.go_module_hints.clone())
            .unwrap_or_default();
        if !hints.is_empty() {
            return Ok(hints);
        }
    }
    anyhow::bail!("timed out waiting for go module hints")
}
