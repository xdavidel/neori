//! Bind actions with arguments: `focus` on the move actions, workspace references and
//! `switch-layout`.

use neori_config::{Action, Config, WorkspaceReference};
use neori_ipc::{ColumnDisplay, LayoutSwitchTarget, WorkspaceReferenceArg};

/// The actions of the binds of `binds`, in order.
#[track_caller]
fn actions(binds: &str) -> Vec<Action> {
    let config = Config::parse_mem(&format!("neori.strict(true)\n{binds}"))
        .unwrap_or_else(|e| panic!("{e:?}"));
    config
        .binds
        .0
        .iter()
        .map(|b| b.press_action().cloned().unwrap())
        .collect()
}

#[track_caller]
fn error(binds: &str) -> String {
    match Config::parse_mem(&format!("neori.strict(true)\n{binds}")) {
        Ok(_) => panic!("expected an error for {binds}"),
        Err(err) => format!("{err:?}"),
    }
}

#[test]
fn move_actions_take_focus() {
    let got = actions(
        r#"
        neori.bind("Mod+1", { move_column_to_workspace = 2 })
        neori.bind("Mod+2", { move_column_to_workspace = 2, focus = false })
        neori.bind("Mod+3", { move_column_to_workspace = { "web", focus = false } })
        neori.bind("Mod+4", { move_window_to_workspace = 3, focus = false })
        neori.bind("Mod+5", { move_column_left = true, focus = false })
        neori.bind("Mod+6", { move_window_to_workspace_down = true, focus = false })
        neori.bind("Mod+7", "move-column-right")
        "#,
    );
    assert_eq!(
        got,
        [
            Action::MoveColumnToWorkspace {
                reference: WorkspaceReference::Index(2),
                focus: true,
            },
            Action::MoveColumnToWorkspace {
                reference: WorkspaceReference::Index(2),
                focus: false,
            },
            Action::MoveColumnToWorkspace {
                reference: WorkspaceReference::Name("web".to_owned()),
                focus: false,
            },
            Action::MoveWindowToWorkspace {
                window_id: None,
                reference: WorkspaceReference::Index(3),
                focus: false,
            },
            Action::MoveColumnLeft { focus: false },
            Action::MoveWindowToWorkspaceDown { focus: false },
            Action::MoveColumnRight { focus: true },
        ]
    );
}

#[test]
fn workspace_references_are_checked() {
    // These used to become workspace 0, silently.
    assert!(error(r#"neori.bind("Mod+1", { focus_workspace = true })"#)
        .contains("focus_workspace: expected a workspace index or name, got boolean"));
    assert!(
        error(r#"neori.bind("Mod+1", { move_column_to_workspace = { focus = false } })"#)
            .contains("expected a workspace index or name, got nil")
    );
    assert!(error(r#"neori.bind("Mod+1", { focus_workspace = 300 })"#).contains("out of range"));
    assert!(
        error(r#"neori.bind("Mod+1", { move_column_left = true, focus = "no" })"#)
            .contains("focus: expected a boolean, got string")
    );
}

#[test]
fn switch_layout() {
    let got = actions(
        r#"
        neori.bind("Mod+1", "switch-layout next")
        neori.bind("Mod+2", "switch_layout prev")
        neori.bind("Mod+3", "switch-layout 1")
        neori.bind("Mod+4", { switch_layout = "next" })
        neori.bind("Mod+5", { switch_layout = 2 })
        "#,
    );
    assert_eq!(
        got,
        [
            LayoutSwitchTarget::Next,
            LayoutSwitchTarget::Prev,
            LayoutSwitchTarget::Index(1),
            LayoutSwitchTarget::Next,
            LayoutSwitchTarget::Index(2),
        ]
        .map(|layout| Action::SwitchLayout { layout })
    );
    assert!(error(r#"neori.bind("Mod+1", "switch-layout sideways")"#).contains("invalid layout"));
}

#[test]
fn dynamic_cast_target() {
    let got = actions(
        r#"
        neori.bind("Mod+1", "set-dynamic-cast-window")
        neori.bind("Mod+2", { set_dynamic_cast_window = true })
        neori.bind("Mod+3", { set_dynamic_cast_window = 42 })
        neori.bind("Mod+4", "set_dynamic_cast_monitor")
        neori.bind("Mod+5", { set_dynamic_cast_monitor = "HDMI-A-1" })
        neori.bind("Mod+6", "clear-dynamic-cast-target")
        neori.bind("Mod+7", { clear_dynamic_cast_target = true })
        "#,
    );
    assert_eq!(
        got,
        [
            Action::SetDynamicCastWindow { id: None },
            Action::SetDynamicCastWindow { id: None },
            Action::SetDynamicCastWindow { id: Some(42) },
            Action::SetDynamicCastMonitor { output: None },
            Action::SetDynamicCastMonitor {
                output: Some("HDMI-A-1".to_owned())
            },
            Action::ClearDynamicCastTarget {},
            Action::ClearDynamicCastTarget {},
        ]
    );

    let err = error(r#"neori.bind("Mod+1", { set_dynamic_cast_window = "firefox" })"#);
    assert!(err.contains("a window id"), "{err}");
}

#[test]
fn every_ipc_action_can_be_bound() {
    // Actions without a hand-written parser come from the IPC definition.
    let got = actions(
        r#"
        neori.bind("Mod+1", "focus-window-or-workspace-down")
        neori.bind("Mod+2", { power_on_monitors = true })
        neori.bind("Mod+3", { focus_monitor = "HDMI-A-1" })
        neori.bind("Mod+4", { move_window_to_monitor = { id = 3, output = "DP-1" } })
        neori.bind("Mod+5", { move_column_to_index = 2 })
        neori.bind("Mod+6", { move_column_to_index = { index = 2, focus = false } })
        neori.bind("Mod+7", { set_column_display = "tabbed" })
        neori.bind("Mod+8", { set_workspace_name = { name = "web", workspace = 2 } })
        neori.bind("Mod+9", { move_workspace_to_monitor = { output = "DP-1", reference = "web" } })
        neori.bind("Mod+0", "center-window")
        "#,
    );
    assert_eq!(
        got,
        [
            Action::FocusWindowOrWorkspaceDown {},
            Action::PowerOnMonitors {},
            Action::FocusMonitor {
                output: "HDMI-A-1".to_owned()
            },
            Action::MoveWindowToMonitor {
                id: Some(3),
                output: "DP-1".to_owned()
            },
            Action::MoveColumnToIndex {
                index: 2,
                focus: true
            },
            Action::MoveColumnToIndex {
                index: 2,
                focus: false
            },
            Action::SetColumnDisplay {
                display: ColumnDisplay::Tabbed
            },
            Action::SetWorkspaceName {
                name: "web".to_owned(),
                workspace: Some(WorkspaceReferenceArg::Index(2)),
            },
            Action::MoveWorkspaceToMonitor {
                output: "DP-1".to_owned(),
                reference: Some(WorkspaceReferenceArg::Name("web".to_owned())),
            },
            Action::CenterWindow { id: None },
        ]
    );
}

#[test]
fn ipc_action_arguments_are_checked() {
    let err = error(r#"neori.bind("Mod+1", "focus-monitor")"#);
    assert!(err.contains("missing field `output`"), "{err}");

    let err = error(r#"neori.bind("Mod+1", { center_window = { idd = 3 } })"#);
    assert!(err.contains("unknown argument `idd`"), "{err}");

    let err = error(r#"neori.bind("Mod+1", { focus_window = { id = "x" } })"#);
    assert!(err.contains("focus_window"), "{err}");

    // No lone value fills a floating move: it needs x and y.
    let err = error(r#"neori.bind("Mod+1", { move_floating_window = 5 })"#);
    assert!(err.contains("a table of arguments"), "{err}");

    // Internal actions stay out of reach.
    let err = error(r#"neori.bind("Mod+1", "xx-hotkey-press")"#);
    assert!(err.contains("unknown action"), "{err}");
    let err = error(r#"neori.bind("Mod+1", { not_an_action = true })"#);
    assert!(err.contains("unknown key `not_an_action`"), "{err}");
}

