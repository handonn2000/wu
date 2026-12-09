use super::*;

#[gpui::test]
async fn slider_position_picks_the_nearest_effort(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = crate::session::tests::new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let (picker, cx) = cx
        .add_window_view(|window, cx| ModelPicker::new(session.clone(), store.clone(), window, cx));
    let ladder = [
        ReasoningLevel::Low,
        ReasoningLevel::Medium,
        ReasoningLevel::High,
        ReasoningLevel::Max,
    ];
    let reasoning_at = |x: f32, cx: &mut gpui::VisualTestContext| {
        picker.update(cx, |picker, cx| {
            picker.slider_bounds.set(Some(Bounds::new(
                point(px(100.), px(0.)),
                size(px(2. * THUMB_INSET + 300.), px(SLIDER_HEIGHT)),
            )));
            picker.set_effort_at(px(x), &ladder, cx);
        });
        session.read_with(cx, |session, _| session.settings().reasoning)
    };
    assert_eq!(reasoning_at(0., cx), Some(ReasoningLevel::Low));
    assert_eq!(
        reasoning_at(100. + THUMB_INSET + 95., cx),
        Some(ReasoningLevel::Medium)
    );
    assert_eq!(
        reasoning_at(100. + THUMB_INSET + 210., cx),
        Some(ReasoningLevel::High)
    );
    assert_eq!(reasoning_at(2000., cx), Some(ReasoningLevel::Max));
}

#[gpui::test]
async fn a_quick_click_on_the_slider_does_not_leave_it_dragging(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = crate::session::tests::new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let (picker, cx) = cx
        .add_window_view(|window, cx| ModelPicker::new(session.clone(), store.clone(), window, cx));
    crate::session::tests::run_until(cx, |cx| {
        picker.read_with(cx, |picker, _| picker.slider_bounds.get().is_some())
    });
    let bounds = picker
        .read_with(cx, |picker, _| picker.slider_bounds.get())
        .expect("slider was drawn");
    let position = bounds.center();
    cx.simulate_mouse_down(position, MouseButton::Left, gpui::Modifiers::none());
    assert!(picker.read_with(cx, |picker, _| picker.dragging_slider));
    cx.simulate_mouse_up(position, MouseButton::Left, gpui::Modifiers::none());
    assert!(!picker.read_with(cx, |picker, _| picker.dragging_slider));
}

#[gpui::test]
async fn picking_a_permission_mode_saves_it_and_returns(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = crate::session::tests::new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let (picker, cx) = cx
        .add_window_view(|window, cx| ModelPicker::new(session.clone(), store.clone(), window, cx));
    picker.update(cx, |picker, cx| picker.show_permissions(cx));
    cx.run_until_parked();
    picker.update_in(cx, |picker, window, cx| {
        picker.pick_permission(PermissionMode::FullAccess, window, cx)
    });
    assert_eq!(
        session.read_with(cx, |session, _| session.settings().permission),
        PermissionMode::FullAccess
    );
    assert!(picker.read_with(cx, |picker, _| picker.page == Page::Settings));
}

#[test]
fn compact_list_fits_rows_up_to_seven() {
    assert_eq!(compact_list_height(0), 4. * 34. + 8.);
    assert_eq!(compact_list_height(3), 3. * 34. + 8.);
    assert_eq!(compact_list_height(20), 7. * 34. + 8.);
}

#[test]
fn full_tray_grows_with_settings_then_caps() {
    assert_eq!(full_tray_height(0, false), 0.);
    assert_eq!(full_tray_height(2, false), 71.);
    assert_eq!(full_tray_height(1, true), 32. + 24. + 36. + 2. + 7.);
    assert_eq!(full_tray_height(12, true), FULL_TRAY_MAX_HEIGHT);
}
