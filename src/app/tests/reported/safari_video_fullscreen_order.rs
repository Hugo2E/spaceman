//! #1000: exiting Safari HTML5 video fullscreen swapped Safari (left) and
//! Claude (right). Safari opens a separate window (never tiled, briefly seen
//! as floating) and puts that window into native fullscreen while leaving the
//! browser tile on the original desktop with `AXFullScreen = false`.
//! Reported by @ste.

use super::super::reconciliation::{app_window, apps_observation, column, studio_display};
use super::super::*;

fn empty_safari_with_claude(
    safari_app: &AppInstanceId,
    claude: &crate::PhysicalWindowId,
    claude_frame: crate::Rect,
) -> crate::NativeObservation {
    let mut obs = apps_observation(&[("com.anthropic.claudefordesktop", claude, claude_frame)]);
    obs.applications.push(crate::AppObservation::Complete {
        app: crate::ObservedApplication {
            id: safari_app.clone(),
            bundle_id: "com.apple.Safari".into(),
        },
        focused: None,
        windows: Vec::new(),
    });
    obs
}

#[test]
fn separate_video_fullscreen_window_keeps_browser_tile_on_its_original_side() {
    let safari = app_window(10, 1, 100);
    let video = app_window(10, 1, 200);
    let claude = app_window(20, 1, 101);
    let (left, right, full) = (column(0, 1280), column(1280, 1280), column(0, 2560));
    let mut rt = runtime(FakeBackend {
        focused: Some(safari.clone()),
        frames: [(safari.clone(), left), (claude.clone(), right)].into(),
        observation: Some(apps_observation(&[
            ("com.apple.Safari", &safari, left),
            ("com.anthropic.claudefordesktop", &claude, right),
        ])),
        ..FakeBackend::default()
    });
    bind(&mut rt, WorkspaceId::ONE, &safari);
    bind(&mut rt, WorkspaceId::ONE, &claude);
    let cancelled = AtomicBool::new(false);
    rt.cycle(studio_display(), &cancelled).unwrap();
    assert_eq!(rt.backend.frames[&safari], left);
    assert_eq!(rt.backend.frames[&claude], right);

    // Safari spawns a separate fullscreen video window while leaving the
    // browser tile off screen on the original desktop (AXFullScreen = false).
    rt.backend.frames.remove(&safari);
    rt.backend.server_frames.insert(safari.clone(), left);
    rt.backend.ordered_out.insert(safari.window_id);
    rt.backend.server_frames.insert(video.clone(), full);
    rt.backend.native_fullscreen.insert(video.clone());
    rt.backend.focused = Some(video.clone());
    rt.backend.observation = Some(empty_safari_with_claude(&safari.app, &claude, right));
    rt.cycle(studio_display(), &cancelled).unwrap();
    rt.backend.advance(OMISSION_SETTLE * 2);
    rt.cycle(studio_display(), &cancelled).unwrap();
    assert_eq!(rt.workspaces.workspace_of(&safari), None);
    assert_eq!(rt.backend.frames[&claude], full);

    // Exiting video fullscreen closes the video window and reveals Safari again.
    rt.backend.native_fullscreen.remove(&video);
    rt.backend.server_frames.remove(&video);
    rt.backend.server_frames.remove(&safari);
    rt.backend.ordered_out.remove(&safari.window_id);
    rt.backend.frames.insert(safari.clone(), left);
    rt.backend.focused = Some(safari.clone());
    rt.backend.observation = Some(apps_observation(&[
        ("com.apple.Safari", &safari, left),
        ("com.anthropic.claudefordesktop", &claude, full),
    ]));
    rt.cycle(studio_display(), &cancelled).unwrap();

    assert_eq!(rt.workspaces.workspace_of(&safari), Some(WorkspaceId::ONE));
    assert_eq!(
        rt.backend.frames[&safari], left,
        "Safari must return to the left instead of swapping with Claude"
    );
    assert_eq!(rt.backend.frames[&claude], right);
}

#[test]
fn minimized_browser_tile_is_not_remembered_for_separate_video_fullscreen() {
    let safari = app_window(10, 1, 100);
    let video = app_window(10, 1, 200);
    let claude = app_window(20, 1, 101);
    let (left, right, full) = (column(0, 1280), column(1280, 1280), column(0, 2560));
    let mut rt = runtime(FakeBackend {
        focused: Some(safari.clone()),
        frames: [(safari.clone(), left), (claude.clone(), right)].into(),
        observation: Some(apps_observation(&[
            ("com.apple.Safari", &safari, left),
            ("com.anthropic.claudefordesktop", &claude, right),
        ])),
        ..FakeBackend::default()
    });
    bind(&mut rt, WorkspaceId::ONE, &safari);
    bind(&mut rt, WorkspaceId::ONE, &claude);
    let cancelled = AtomicBool::new(false);
    rt.cycle(studio_display(), &cancelled).unwrap();

    // Browser tile is explicitly minimized while the separate video window is fullscreen.
    rt.backend.frames.remove(&safari);
    rt.backend.server_frames.insert(safari.clone(), left);
    rt.backend.ordered_out.insert(safari.window_id);
    rt.backend.set_aside.insert(safari.clone());
    rt.backend.server_frames.insert(video.clone(), full);
    rt.backend.native_fullscreen.insert(video.clone());
    rt.backend.observation = Some(empty_safari_with_claude(&safari.app, &claude, right));
    rt.cycle(studio_display(), &cancelled).unwrap();
    rt.backend.advance(OMISSION_SETTLE * 2);
    rt.cycle(studio_display(), &cancelled).unwrap();
    assert_eq!(rt.workspaces.workspace_of(&safari), None);

    // Un-minimizing on workspace 2 keeps it on workspace 2 instead of pulling it back.
    let two = WorkspaceId::new(2).unwrap();
    rt.switch(two, studio_display(), &cancelled).unwrap();
    rt.backend.native_fullscreen.remove(&video);
    rt.backend.set_aside.remove(&safari);
    rt.backend.server_frames.remove(&video);
    rt.backend.server_frames.remove(&safari);
    rt.backend.ordered_out.remove(&safari.window_id);
    rt.backend.frames.insert(safari.clone(), left);
    rt.backend.observation = Some(apps_observation(&[("com.apple.Safari", &safari, left)]));
    rt.cycle(studio_display(), &cancelled).unwrap();

    assert_eq!(rt.workspaces.workspace_of(&safari), Some(two));
}
