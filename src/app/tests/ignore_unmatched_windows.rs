use super::*;

fn terminal_only() -> Config {
    Config::parse(
        r#"
version = 1
[settings]
layout = "grid"
ignore_unmatched_windows = true

[[rules]]
bundle_id = "com.apple.Terminal"
action = "tile"
"#,
    )
    .unwrap()
}

#[test]
fn terminal_only_grid_never_owns_or_moves_unmatched_windows() {
    let terminal: Vec<_> = (10..14)
        .map(|id| (window(id), frame(30 * id as i32)))
        .collect();
    let mut browser = window(20);
    browser.app.pid = 2;
    let browser_frame = frame(450);
    let mut utility = window(30);
    utility.app.pid = 3;
    let utility_frame = frame(500);
    let mut observation = observation_for_windows("com.apple.Terminal", &terminal[0].0, &terminal);
    observation
        .applications
        .extend(observation_for("com.apple.Safari", &browser, browser_frame).applications);
    observation
        .applications
        .extend(observation_for("com.apple.Stickies", &utility, utility_frame).applications);
    let mut backend = FakeBackend {
        observation: Some(observation),
        ..FakeBackend::default()
    };
    backend.frames.extend(terminal.clone());
    backend.frames.insert(browser.clone(), browser_frame);
    backend.frames.insert(utility.clone(), utility_frame);
    let mut rt = runtime_with_config(backend, terminal_only());
    let outputs = outputs();
    let cancelled = AtomicBool::new(false);
    rt.cycle(outputs.clone(), &cancelled).unwrap();

    let frames: Vec<_> = terminal
        .iter()
        .map(|(win, _)| rt.backend.frames[win])
        .collect();
    assert!(
        frames
            .iter()
            .all(|f| f.width == frames[0].width && f.height == frames[0].height)
    );
    assert_ne!(frames[0].y, frames[3].y);
    assert_eq!(
        rt.workspaces.engine(WorkspaceId::ONE).bound_windows().len(),
        4
    );

    rt.switch_workspace(
        WorkspaceId::TWO,
        outputs,
        &cancelled,
        crate::app::commands::CommandOrigin::Explicit,
    )
    .unwrap();
    for (ignored, original) in [(browser, browser_frame), (utility, utility_frame)] {
        assert_eq!(rt.workspaces.residency(&ignored), None);
        assert_eq!(rt.backend.frames[&ignored], original);
        assert!(!rt.backend.parked_writes.contains(&ignored));
    }
}

#[test]
fn enabling_the_allowlist_restores_previously_parked_unmatched_windows() {
    let browser = window(20);
    let browser_frame = frame(450);
    let parked_frame = crate::Rect {
        x: -2500,
        ..browser_frame
    };
    let mut backend = FakeBackend {
        observation: Some(observation_for("com.apple.Safari", &browser, browser_frame)),
        rule_probes: HashMap::from([(20, ("com.apple.Safari", None, true))]),
        ..FakeBackend::default()
    };
    backend.frames.insert(browser.clone(), parked_frame);
    let mut rt = runtime(backend);
    bind(&mut rt, WorkspaceId::TWO, &browser);
    assert!(rt.mark_parked(browser.clone(), browser_frame));

    rt.replace_config(terminal_only());
    rt.cycle(outputs(), &AtomicBool::new(false)).unwrap();

    assert_eq!(rt.workspaces.residency(&browser), None);
    assert!(!rt.parked.contains_key(&browser));
    assert_eq!(rt.backend.frames[&browser], browser_frame);
}

#[test]
fn a_switch_immediately_after_reload_does_not_park_a_now_ignored_window() {
    let browser = window(20);
    let original = frame(450);
    let mut backend = FakeBackend {
        rule_probes: HashMap::from([(20, ("com.apple.Safari", None, true))]),
        ..FakeBackend::default()
    };
    backend.frames.insert(browser.clone(), original);
    let mut rt = runtime(backend);
    bind(&mut rt, WorkspaceId::ONE, &browser);
    rt.replace_config(terminal_only());
    rt.switch(WorkspaceId::TWO, outputs(), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(rt.workspaces.residency(&browser), None);
    assert_eq!(rt.backend.frames[&browser], original);
    assert!(!rt.backend.parked_writes.contains(&browser));
}

#[test]
fn a_blocked_ignored_orphan_keeps_its_recovery_record_without_blocking_terminal() {
    let terminal = window(10);
    let browser = window(20);
    let mut browser = browser;
    browser.app.pid = 2;
    let original = crate::Rect {
        width: 900,
        ..frame(15)
    };
    let parked_frame = crate::geometry::parked_frame_clear_of(
        outputs().main().frame,
        &outputs().frames().collect::<Vec<_>>(),
        &outputs().screens(),
        original,
    );
    let mut backend = FakeBackend {
        observation: Some(observation_for("com.apple.Terminal", &terminal, frame(50))),
        rule_probes: HashMap::from([(20, ("com.apple.Safari", None, true))]),
        refuses_position: Some(|rect| rect.width == 900),
        ..FakeBackend::default()
    };
    backend.frames.insert(terminal.clone(), frame(50));
    backend.frames.insert(browser.clone(), parked_frame);
    let mut rt = runtime_with_config(backend, terminal_only());
    assert!(rt.mark_parked(browser.clone(), original));
    rt.cycle(outputs(), &AtomicBool::new(false)).unwrap();
    assert_eq!(rt.parked.get(&browser), Some(&original));
    assert_eq!(
        rt.workspaces.workspace_of(&terminal),
        Some(WorkspaceId::ONE)
    );
    assert_eq!(rt.workspaces.residency(&browser), None);
}

#[test]
fn unreadable_title_does_not_release_a_previously_allowed_tile() {
    let terminal = window(10);
    let mut backend = FakeBackend {
        observation: Some(observation_for("com.apple.Terminal", &terminal, frame(50))),
        rule_probes: HashMap::from([(10, ("com.apple.Terminal", None, false))]),
        ..FakeBackend::default()
    };
    backend.frames.insert(terminal.clone(), frame(50));
    let mut rt = runtime(backend);
    bind(&mut rt, WorkspaceId::ONE, &terminal);
    rt.replace_config(
        Config::parse(
            r#"
version = 1
[settings]
ignore_unmatched_windows = true
[[rules]]
bundle_id = "com.apple.Terminal"
title = "Shell"
action = "tile"
"#,
        )
        .unwrap(),
    );
    rt.cycle(outputs(), &AtomicBool::new(false)).unwrap();
    assert_eq!(
        rt.workspaces.workspace_of(&terminal),
        Some(WorkspaceId::ONE)
    );

    rt.backend
        .rule_probes
        .insert(10, ("com.apple.Terminal", None, true));
    rt.cycle(outputs(), &AtomicBool::new(false)).unwrap();
    assert_eq!(rt.workspaces.residency(&terminal), None);
}
