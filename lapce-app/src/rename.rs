use std::{path::PathBuf, rc::Rc};

use floem::{
    ext_event::create_ext_action,
    peniko::kurbo::Rect,
    prelude::Modifiers,
    reactive::{RwSignal, Scope, SignalGet, SignalUpdate, SignalWith},
};
use lapce_core::{command::FocusCommand, mode::Mode};
use lapce_rpc::proxy::ProxyResponse;
use lsp_types::Position;

use crate::{
    command::{CommandExecuted, CommandKind, InternalCommand, LapceCommand},
    keypress::{KeyPressFocus, condition::Condition},
    window_tab::{CommonData, Focus},
};

#[derive(Clone, Debug)]
pub struct RenameData {
    pub active: RwSignal<bool>,
    pub text: RwSignal<String>,
    pub start: RwSignal<usize>,
    pub position: RwSignal<Position>,
    pub path: RwSignal<PathBuf>,
    pub layout_rect: RwSignal<Rect>,
    pub common: Rc<CommonData>,
}

impl KeyPressFocus for RenameData {
    fn get_mode(&self) -> Mode {
        Mode::Insert
    }

    fn check_condition(&self, condition: Condition) -> bool {
        matches!(condition, Condition::RenameFocus | Condition::ModalFocus)
    }

    fn run_command(
        &self,
        command: &LapceCommand,
        _count: Option<usize>,
        _mods: Modifiers,
    ) -> CommandExecuted {
        match &command.kind {
            CommandKind::Workbench(_) => {}
            CommandKind::Scroll(_) => {}
            CommandKind::Focus(cmd) => {
                self.run_focus_command(cmd);
            }
            CommandKind::Edit(_)
            | CommandKind::Move(_)
            | CommandKind::MultiSelection(_) => {
                // self.editor.run_command(command, count, mods);
            }
            CommandKind::MotionMode(_) => {}
        }
        CommandExecuted::Yes
    }

    fn receive_char(&self, _c: &str) {
        // self.editor.receive_char(c);
    }
}

impl RenameData {
    pub fn new(cx: Scope, common: Rc<CommonData>) -> Self {
        cx.enter(|| Self {
            common,
            active: Default::default(),
            text: Default::default(),
            start: Default::default(),
            position: Default::default(),
            path: Default::default(),
            layout_rect: Default::default(),
        })
    }

    pub fn start(
        &self,
        path: PathBuf,
        placeholder: String,
        start: usize,
        position: Position,
    ) {
        self.text.set(placeholder);
        // self.editor.cursor().update(|cursor| {
        //     cursor.set_insert(Selection::region(
        //         0,
        //         placeholder.len(),
        //         CursorAffinity::Backward,
        //     ))
        // });
        self.path.set(path);
        self.start.set(start);
        self.position.set(position);
        self.active.set(true);
        self.common.focus.set(Focus::Rename);
    }

    fn run_focus_command(&self, cmd: &FocusCommand) -> CommandExecuted {
        match cmd {
            FocusCommand::ModalClose => {
                self.cancel();
            }
            FocusCommand::ConfirmRename => {
                self.confirm();
            }
            _ => return CommandExecuted::No,
        }
        CommandExecuted::Yes
    }

    fn cancel(&self) {
        self.active.set(false);
        if let Focus::Rename = self.common.focus.get_untracked() {
            self.common.focus.set(Focus::Workbench);
        }
    }

    fn confirm(&self) {
        let new_name = self.text.with_untracked(|s| s.trim().to_string());
        if !new_name.is_empty() {
            let path = self.path.get_untracked();
            let position = self.position.get_untracked();
            let internal_command = self.common.internal_command;
            let send = create_ext_action(self.common.scope, move |result| {
                if let Ok(ProxyResponse::Rename { edit }) = result {
                    internal_command
                        .send(InternalCommand::ApplyWorkspaceEdit { edit });
                }
            });
            self.common
                .proxy
                .rename(path, position, new_name, move |result| {
                    send(result);
                });
        }
        self.cancel();
    }
}
