use helix_view::editor::Action;

use super::*;

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread")]
async fn clicking_buffer_tab_switches_buffers() -> anyhow::Result<()> {
    use termina::event::{Modifiers, MouseButton, MouseEvent, MouseEventKind};

    let dir = tempfile::tempdir()?;
    let first = dir.path().join("first.txt");
    let second = dir.path().join("second.txt");
    std::fs::write(&first, "first\n")?;
    std::fs::write(&second, "second\n")?;

    let mut app = helpers::AppBuilder::new().build()?;
    app.editor.bufferline_visible = true;
    let first_id = app.editor.open(&first, Action::Load)?;
    let second_id = app.editor.open(&second, Action::Replace)?;
    assert_eq!(app.editor.tree.get(app.editor.tree.focus).doc, second_id);

    // Render the bufferline so its tab hit regions are populated.
    app.editor.needs_redraw = true;
    helpers::run_event_loop_until_idle(&mut app).await;
    helpers::send_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: Modifiers::NONE,
        },
    )
    .await?;

    assert_eq!(app.editor.tree.get(app.editor.tree.focus).doc, first_id);
    app.close().await;
    Ok(())
}
