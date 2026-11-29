use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, TryRecvError, channel},
    },
    time::Instant,
};

use anyhow::Result;
use floem::{
    ext_event::create_ext_action,
    prelude::Modifiers,
    reactive::{
        Effect, ReadSignal, RwSignal, Scope, SignalGet, SignalRead, SignalUpdate,
        SignalWith, SignalWrite, SyncReadSignal, SyncRwSignal, SyncWriteSignal,
        UpdaterEffect, WriteSignal,
    },
};
use itertools::Itertools;
use lapce_core::{
    buffer::rope_text::RopeText, command::FocusCommand, language::LapceLanguage,
    line_ending::LineEnding, mode::Mode, movement::Movement, syntax::Syntax,
};
use lapce_rpc::proxy::{PathRequest, ProxyResponse};
use lapce_xi_rope::Rope;
use lsp_types::{DocumentSymbol, DocumentSymbolResponse};
use nucleo::Utf32Str;
use strum::{EnumMessage, IntoEnumIterator};

use self::{
    item::{PaletteItem, PaletteItemContent},
    kind::PaletteKind,
};
use crate::{
    command::{
        CommandExecuted, CommandKind, InternalCommand, LapceCommand, WindowCommand,
    },
    debug::{RunDebugConfigs, RunDebugMode},
    editor::{
        EditorData,
        location::{EditorLocation, EditorPosition},
    },
    keypress::{KeyPressData, KeyPressFocus, condition::Condition},
    lsp::path_from_url,
    main_split::MainSplitData,
    source_control::SourceControlData,
    window_tab::{CommonData, Focus},
    workspace::{LapceWorkspace, LapceWorkspaceType, SshHost},
};

pub mod item;
pub mod kind;

pub const DEFAULT_RUN_TOML: &str = include_str!("../../defaults/run.toml");

#[derive(Clone)]
pub struct PaletteData {
    run_id_counter: Arc<AtomicU64>,
    pub workspace: Arc<LapceWorkspace>,
    pub index: SyncRwSignal<usize>,
    pub preselect_index: RwSignal<Option<usize>>,
    pub items: ReadSignal<imbl::Vector<PaletteItem>>,
    pub filtered_items: SyncReadSignal<imbl::Vector<PaletteItem>>,
    pub input: RwSignal<String>,
    pub kind: RwSignal<PaletteKind>,
    pub preview_editor: EditorData,
    pub has_preview: RwSignal<bool>,
    pub keypress: ReadSignal<KeyPressData>,
    /// Listened on for which entry in the palette has been clicked
    pub clicked_index: RwSignal<Option<usize>>,
    pub executed_commands: Rc<RefCell<HashMap<String, Instant>>>,
    pub executed_run_configs: Rc<RefCell<HashMap<(RunDebugMode, String), Instant>>>,
    pub main_split: MainSplitData,
    pub references: RwSignal<Vec<EditorLocation>>,
    pub source_control: SourceControlData,
    pub common: Rc<CommonData>,
    left_diff_path: RwSignal<Option<PathBuf>>,
    file_chooser_directory: RwSignal<Option<PathBuf>>,
}

impl std::fmt::Debug for PaletteData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaletteData").finish()
    }
}

impl PaletteData {
    pub fn new(
        cx: Scope,
        workspace: Arc<LapceWorkspace>,
        main_split: MainSplitData,
        keypress: ReadSignal<KeyPressData>,
        source_control: SourceControlData,
        common: Rc<CommonData>,
    ) -> Self {
        let preview_editor = main_split.editors.make_local(cx, common.clone());

        let (palette, items_setter, filtered_items_setter) = cx.enter(move || {
            let (items, items_setter) = RwSignal::new_split(Default::default());
            let (filtered_items, filtered_items_setter) =
                SyncRwSignal::new_sync_split(Default::default());

            let palette = Self {
                run_id_counter: Default::default(),
                main_split,
                workspace,
                index: SyncRwSignal::new_sync(Default::default()),
                preselect_index: Default::default(),
                items,
                filtered_items,
                preview_editor,
                has_preview: Default::default(),
                input: Default::default(),
                kind: RwSignal::new(PaletteKind::Inactive),
                keypress,
                clicked_index: Default::default(),
                executed_commands: Default::default(),
                executed_run_configs: Default::default(),
                references: Default::default(),
                source_control,
                common,
                left_diff_path: Default::default(),
                file_chooser_directory: Default::default(),
            };
            (palette, items_setter, filtered_items_setter)
        });

        let (req_tx, req_rx) = channel();

        std::thread::Builder::new()
            .name("PaletteUpdateProcess".to_owned())
            .spawn({
                let run_id = palette.run_id_counter.clone();
                let index = palette.index.write_only();

                move || {
                    Self::update_process(
                        run_id,
                        req_rx,
                        filtered_items_setter,
                        index,
                    );
                }
            })
            .unwrap();

        cx.enter(|| {
            // Update preview when filtered items or index change.
            UpdaterEffect::new(
                {
                    let index = palette.index.read_only();
                    let filtered_items = palette.filtered_items;
                    move || (filtered_items.get(), index.get())
                },
                {
                    let palette = palette.clone();

                    move |(filtered_items, index)| {
                        palette.preview(filtered_items, index);
                    }
                },
            );

            // Update items for filtering source when input change results in kind change
            // This effect doesn't subscribe to kind directly, but still tracks to and from
            // Inactive via input change (both run and close et input to empty).
            Effect::new({
                let kind = palette.kind.write_only();
                let input = palette.input.read_only();
                let has_preview = palette.has_preview.write_only();
                let run_id_counter = palette.run_id_counter.clone();

                // TODO: This is a fat clone of palette :/
                let palette = palette.clone();

                move |prev_kind| {
                    Effect::batch(|| {
                        let input = input.read();

                        let kind = kind
                            .try_update(|kind| {
                                *kind = kind.get_palette_kind(&input);
                                *kind
                            })
                            .unwrap();

                        if Some(kind) != prev_kind {
                            has_preview.set(false);
                            items_setter.update(|items| items.clear());

                            // Bump run_id even if palette switches to Inactive to abort all incoming updates
                            // to filtered items.
                            let run_id =
                                run_id_counter.fetch_add(1, Ordering::Relaxed) + 1;

                            palette.update_items(kind, run_id, items_setter);
                        }
                        kind
                    })
                }
            });

            // Handle pointer click on item to select & execute it immediately.
            UpdaterEffect::new(
                {
                    let clicked_index = palette.clicked_index.read_only();
                    move || clicked_index.get()
                },
                {
                    let index = palette.index.write_only();
                    let palette = palette.clone();

                    move |clicked_index| {
                        if let Some(clicked_index) = clicked_index {
                            // Batch to not trigger new preview when index changes.
                            Effect::batch(|| {
                                index.set(clicked_index);
                                palette.select();
                            });
                        }
                    }
                },
            );

            // Send new input for filtering. "responses" are set directly into filtered_items which is
            // thread-safe. There was ChannelSignal before but it spawns an extra thread which reads from
            // channel and updates value which is Arc anyways plus does about same signaling.
            Effect::new({
                // TODO: run_id is actually a signal that items has changed to abort computation faster,
                // but maybe there is a better way to handle it. Could be just hash.
                // Floem has some primitives in virtual list which use hashing to decide whether to update.
                // Or maybe pending filtering operation should be canceled here, where
                // new data is submitted. Maybe there should be different structure than
                // channel - we don't really need to store all intermediate results.
                let curent_run_id = palette.run_id_counter.clone();

                let kind = palette.kind.read_only();
                let input = palette.input.read_only();
                let items = palette.items;
                let preselect_index = palette.preselect_index.write_only();

                move |_| {
                    let mut input = input.get();
                    let stripped_input = kind.get().get_input(&input);

                    // Often input is not modified, so reuse it to save on string copy when sending to channel.
                    if stripped_input != input {
                        input = stripped_input.to_owned();
                    }

                    if let Err(err) = req_tx.send((
                        curent_run_id.load(Ordering::Relaxed),
                        input,
                        items.get(),
                        preselect_index.try_update(|val| val.take()).unwrap(),
                    )) {
                        tracing::error!("{:?}", err);
                    }
                }
            });
        });

        palette
    }

    /// Start and focus the palette for the given kind.
    pub fn run(&self, kind: PaletteKind) {
        Effect::batch(|| {
            self.common.focus.set(Focus::Palette);
            self.kind.set(kind);
            self.input.set(kind.symbol().to_owned());
        });
        // TODO: lapce's text input supported setting cursor position.
        // self.input_editor.cursor().update(|cursor| {
        //     cursor
        //         .set_insert(Selection::caret(symbol.len(), CursorAffinity::Backward))
        // });
    }

    /// Get the placeholder text to use in the palette input field.
    pub fn placeholder_text(&self) -> &'static str {
        match self.kind.get() {
            PaletteKind::SshHost => {
                "Type [user@]host or select a previously connected workspace below"
            }
            PaletteKind::DiffFiles => {
                if self.left_diff_path.with(Option::is_some) {
                    "Select right file"
                } else {
                    "Seleft left file"
                }
            }
            _ => "",
        }
    }

    // TODO: It should be a free function, not taking self. This way we don't need to clone
    // whole palette data and at the same time risk accessing data which shouldn't be accessed.
    fn update_items(
        &self,
        kind: PaletteKind,
        run_id: u64,
        items_setter: WriteSignal<imbl::Vector<PaletteItem>>,
    ) {
        match kind {
            PaletteKind::PaletteHelp => {
                items_setter.set(self.get_palette_help_items());
            }
            PaletteKind::File | PaletteKind::DiffFiles => {
                self.get_files_and_prepend(None, run_id, items_setter);
            }
            PaletteKind::FileChooser => {
                self.get_files_in_file_chooser_dir(run_id, items_setter);
            }
            PaletteKind::HelpAndFile => {
                self.get_files_and_prepend(
                    Some(self.get_palette_help_items()),
                    run_id,
                    items_setter,
                );
            }
            PaletteKind::Line => {
                self.get_lines().map(move |items| items_setter.set(items));
            }
            PaletteKind::Command => {
                items_setter.set(self.get_commands());
            }
            PaletteKind::Workspace => {
                items_setter.set(self.get_workspaces());
            }
            PaletteKind::Reference => {
                items_setter.set(self.get_references());
            }
            PaletteKind::DocumentSymbol => {
                self.get_document_symbols(run_id, items_setter);
            }
            PaletteKind::WorkspaceSymbol => {
                self.get_workspace_symbols(run_id, items_setter);
            }
            PaletteKind::SshHost => {
                items_setter.set(self.get_ssh_hosts());
            }
            #[cfg(windows)]
            PaletteKind::WslHost => {
                items_setter.set(self.get_wsl_hosts());
            }
            PaletteKind::RunAndDebug => {
                self.get_run_configs(run_id, items_setter);
            }
            PaletteKind::ColorTheme => {
                items_setter.set(self.get_color_themes());
            }
            PaletteKind::IconTheme => {
                items_setter.set(self.get_icon_themes());
            }
            PaletteKind::Language => {
                items_setter.set(self.get_languages());
            }
            PaletteKind::LineEnding => {
                items_setter.set(self.get_line_endings());
            }
            PaletteKind::SCMReferences => {
                items_setter.set(self.get_scm_references());
            }
            PaletteKind::TerminalProfile => {
                items_setter.set(self.get_terminal_profiles())
            }
            PaletteKind::Inactive => {}
        }
    }

    fn get_files_in_file_chooser_dir(
        &self,
        run_id: u64,
        items_setter: WriteSignal<imbl::Vector<PaletteItem>>,
    ) {
        let input = self.file_chooser_directory.get_untracked();
        let internal_command_sender = self.common.internal_command.clone();
        let file_chooser_directory_writer = self.file_chooser_directory.write_only();
        let run_id_counter = self.run_id_counter.clone();
        let send =
            create_ext_action(self.common.scope, move |result| match result {
                Ok(ProxyResponse::ReadDirResponse { items, dir }) => {
                    let mut palette_items = Vec::new();
                    let main_path = dir.path.clone();
                    palette_items.push(PaletteItem {
                        content: PaletteItemContent::ConfirmFileChooserEntry {
                            full_path: main_path.clone(),
                        },
                        filter_text: main_path
                            .file_name()
                            .unwrap_or(&OsString::from("/"))
                            .to_str()
                            .unwrap()
                            .to_string(),
                        score: 0,
                        indices: vec![],
                    });
                    if let Some(parent) = main_path.parent() {
                        palette_items.push(PaletteItem {
                            content: PaletteItemContent::FileChooserEntry {
                                path: parent.to_path_buf(),
                                full_path: parent.to_path_buf(),
                                is_dir: true,
                            },
                            filter_text: "..".to_string(),
                            score: 0,
                            indices: vec![],
                        });
                    }
                    for item in items {
                        palette_items.push(PaletteItem {
                            content: PaletteItemContent::FileChooserEntry {
                                path: item.path.clone(),
                                full_path: item.path.clone(),
                                is_dir: item.is_dir,
                            },
                            filter_text: item
                                .path
                                .file_name()
                                .unwrap()
                                .to_str()
                                .unwrap()
                                .to_string(),
                            score: 0,
                            indices: vec![],
                        });
                    }

                    if run_id == run_id_counter.load(Ordering::Relaxed) {
                        items_setter.set(palette_items.into());
                    }
                }
                _ => {
                    internal_command_sender.send(InternalCommand::ShowAlert {
                        title: format!("Error loading files."),
                        msg: format!("Could not load file picker."),
                        buttons: Vec::new(),
                    });
                    file_chooser_directory_writer.set(None);
                }
            });
        let input = match input {
            None => PathRequest::Home,
            Some(path) => PathRequest::Path(path),
        };
        self.common.proxy.read_dir(input, send);
    }

    fn get_palette_help_items(&self) -> imbl::Vector<PaletteItem> {
        PaletteKind::iter()
            .filter_map(|kind| {
                // Don't include PaletteHelp as the user is already here.
                (kind != PaletteKind::PaletteHelp)
                    .then(|| {
                        let symbol = kind.symbol();

                        // Only include palette kinds accessible by typing a prefix into the
                        // palette.
                        (kind == PaletteKind::File || !symbol.is_empty())
                            .then_some(kind)
                    })
                    .flatten()
            })
            .filter_map(|kind| kind.command().map(|cmd| (kind, cmd)))
            .map(|(kind, cmd)| {
                let description = kind.symbol().to_string()
                    + " "
                    + cmd.get_message().unwrap_or("");

                PaletteItem {
                    content: PaletteItemContent::PaletteHelp { cmd },
                    filter_text: description,
                    score: 0,
                    indices: vec![],
                }
            })
            .collect()
    }

    // get the files in the current workspace
    // and prepend items if prepend is some
    // e.g. help_and_file
    fn get_files_and_prepend(
        &self,
        prepend: Option<imbl::Vector<PaletteItem>>,
        run_id: u64,
        items_setter: WriteSignal<imbl::Vector<PaletteItem>>,
    ) {
        let workspace = self.workspace.clone();
        let run_id_counter = self.run_id_counter.clone();

        let send =
            create_ext_action(self.common.scope, move |items: Vec<PathBuf>| {
                let items = items
                    .into_iter()
                    .map(|full_path| {
                        // Strip the workspace prefix off the path, to avoid clutter
                        let path =
                            if let Some(workspace_path) = workspace.path.as_ref() {
                                full_path
                                    .strip_prefix(workspace_path)
                                    .unwrap_or(&full_path)
                                    .to_path_buf()
                            } else {
                                full_path.clone()
                            };
                        let filter_text = path.to_string_lossy().into_owned();
                        PaletteItem {
                            content: PaletteItemContent::File { path, full_path },
                            filter_text,
                            score: 0,
                            indices: Vec::new(),
                        }
                    })
                    .collect::<imbl::Vector<_>>();
                let mut new_items = imbl::Vector::new();
                if let Some(prepend) = prepend {
                    new_items.append(prepend);
                }
                new_items.append(items);
                if run_id == run_id_counter.load(Ordering::Relaxed) {
                    items_setter.set(new_items);
                }
            });
        self.common.proxy.get_files(move |result| {
            if let Ok(ProxyResponse::GetFilesResponse { items }) = result {
                send(items);
            }
        });
    }

    /// Initialize the palette with the lines in the current document.
    fn get_lines(&self) -> Option<imbl::Vector<PaletteItem>> {
        let editor = self.main_split.active_editor.get_untracked();
        let doc = match editor {
            Some(editor) => editor.doc(),
            None => {
                return None;
            }
        };

        let buffer = doc.buffer.get_untracked();
        let last_line_number = buffer.last_line() + 1;
        let last_line_number_len = last_line_number.to_string().len();
        Some(
            buffer
                .text()
                .lines(0..buffer.len())
                .enumerate()
                .map(|(i, l)| {
                    let line_number = i + 1;
                    let text = format!(
                        "{}{} {}",
                        line_number,
                        vec![
                            " ";
                            last_line_number_len - line_number.to_string().len()
                        ]
                        .join(""),
                        l
                    );
                    PaletteItem {
                        content: PaletteItemContent::Line {
                            line: i,
                            content: text.clone(),
                        },
                        filter_text: text,
                        score: 0,
                        indices: vec![],
                    }
                })
                .collect(),
        )
    }

    fn get_commands(&self) -> imbl::Vector<PaletteItem> {
        const EXCLUDED_ITEMS: &[&str] = &["palette.command"];

        self.keypress.with_untracked(|keypress| {
            // Get all the commands we've executed, and sort them by how recently they were
            // executed. Ignore commands without descriptions.
            let mut items: imbl::Vector<PaletteItem> = self
                .executed_commands
                .borrow()
                .iter()
                .sorted_by_key(|(_, i)| *i)
                .rev()
                .filter_map(|(key, _)| {
                    keypress.commands.get(key).and_then(|c| {
                        c.kind.desc().as_ref().map(|m| PaletteItem {
                            content: PaletteItemContent::Command { cmd: c.clone() },
                            filter_text: m.to_string(),
                            score: 0,
                            indices: vec![],
                        })
                    })
                })
                .collect();
            // Add all the rest of the commands, ignoring palette commands (because we're in it)
            // and commands that are sorted earlier due to being executed.
            items.extend(keypress.commands.iter().filter_map(|(_, c)| {
                if EXCLUDED_ITEMS.contains(&c.kind.str()) {
                    return None;
                }

                if self.executed_commands.borrow().contains_key(c.kind.str()) {
                    return None;
                }

                c.kind.desc().as_ref().map(|m| PaletteItem {
                    content: PaletteItemContent::Command { cmd: c.clone() },
                    filter_text: m.to_string(),
                    score: 0,
                    indices: vec![],
                })
            }));

            items
        })
    }

    /// Initialize the palette with all the available workspaces, local and remote.
    fn get_workspaces(&self) -> imbl::Vector<PaletteItem> {
        let workspaces = self
            .common
            .window_common
            .db
            .recent_workspaces()
            .unwrap_or_default();

        workspaces
            .into_iter()
            .filter_map(|w| {
                let text = w.path.as_ref()?.to_str()?.to_string();
                let filter_text = match &w.kind {
                    LapceWorkspaceType::Local => text,
                    LapceWorkspaceType::RemoteSSH(remote) => {
                        format!("[{remote}] {text}")
                    }
                    #[cfg(windows)]
                    LapceWorkspaceType::RemoteWSL(remote) => {
                        format!("[{remote}] {text}")
                    }
                };
                Some(PaletteItem {
                    content: PaletteItemContent::Workspace { workspace: w },
                    filter_text,
                    score: 0,
                    indices: vec![],
                })
            })
            .collect()
    }

    /// Initialize the list of references in the file, from the current editor location.
    fn get_references(&self) -> imbl::Vector<PaletteItem> {
        self.references
            .get_untracked()
            .into_iter()
            .map(|l| {
                let full_path = l.path.clone();
                let mut path = l.path.clone();
                if let Some(workspace_path) = self.workspace.path.as_ref() {
                    path = path
                        .strip_prefix(workspace_path)
                        .unwrap_or(&full_path)
                        .to_path_buf();
                }
                let filter_text = path.to_str().unwrap_or("").to_string();
                PaletteItem {
                    content: PaletteItemContent::Reference { path, location: l },
                    filter_text,
                    score: 0,
                    indices: vec![],
                }
            })
            .collect()
    }

    fn get_document_symbols(
        &self,
        run_id: u64,
        items_setter: WriteSignal<imbl::Vector<PaletteItem>>,
    ) {
        let Some(doc) = self
            .main_split
            .active_editor
            .get_untracked()
            .map(|editor| editor.doc())
        else {
            return;
        };

        let Some(path) = doc
            .content
            .with_untracked(|content| content.path().cloned())
        else {
            return;
        };

        let send = create_ext_action(self.common.scope, {
            let run_id_counter = self.run_id_counter.clone();

            move |result| {
                if let Ok(ProxyResponse::GetDocumentSymbols { resp }) = result {
                    let items = Self::format_document_symbol_resp(resp);
                    if run_id == run_id_counter.load(Ordering::Relaxed) {
                        items_setter.set(items);
                    }
                }
            }
        });

        self.common.proxy.get_document_symbols(path, move |result| {
            send(result);
        });
    }

    fn format_document_symbol_resp(
        resp: DocumentSymbolResponse,
    ) -> imbl::Vector<PaletteItem> {
        match resp {
            DocumentSymbolResponse::Flat(symbols) => symbols
                .iter()
                .map(|s| {
                    let mut filter_text = s.name.clone();
                    if let Some(container_name) = s.container_name.as_ref() {
                        filter_text += container_name;
                    }
                    PaletteItem {
                        content: PaletteItemContent::DocumentSymbol {
                            kind: s.kind,
                            name: s.name.replace('\n', "↵"),
                            range: s.location.range,
                            container_name: s.container_name.clone(),
                        },
                        filter_text,
                        score: 0,
                        indices: Vec::new(),
                    }
                })
                .collect(),
            DocumentSymbolResponse::Nested(symbols) => {
                let mut items = imbl::Vector::new();
                for s in symbols {
                    Self::format_document_symbol(&mut items, None, s)
                }
                items
            }
        }
    }

    fn format_document_symbol(
        items: &mut imbl::Vector<PaletteItem>,
        parent: Option<String>,
        s: DocumentSymbol,
    ) {
        items.push_back(PaletteItem {
            content: PaletteItemContent::DocumentSymbol {
                kind: s.kind,
                name: s.name.replace('\n', "↵"),
                range: s.range,
                container_name: parent,
            },
            filter_text: s.name.clone(),
            score: 0,
            indices: Vec::new(),
        });
        if let Some(children) = s.children {
            let parent = Some(s.name.replace('\n', "↵"));
            for child in children {
                Self::format_document_symbol(items, parent.clone(), child);
            }
        }
    }

    fn get_workspace_symbols(
        &self,
        run_id: u64,
        items_setter: WriteSignal<imbl::Vector<PaletteItem>>,
    ) {
        let input = self.input.get_untracked();
        let run_id_counter = self.run_id_counter.clone();

        let send = create_ext_action(self.common.scope, move |result| {
            let Ok(ProxyResponse::GetWorkspaceSymbols { symbols }) = result else {
                return;
            };

            let items: imbl::Vector<PaletteItem> = symbols
                .iter()
                .map(|s| {
                    // TODO: Should we be using filter text?
                    let mut filter_text = s.name.clone();
                    if let Some(container_name) = s.container_name.as_ref() {
                        filter_text += container_name;
                    }
                    PaletteItem {
                        content: PaletteItemContent::WorkspaceSymbol {
                            kind: s.kind,
                            name: s.name.clone(),
                            location: EditorLocation {
                                path: path_from_url(&s.location.uri),
                                position: Some(EditorPosition::Position(
                                    s.location.range.start,
                                )),
                                scroll_offset: None,
                                ignore_unconfirmed: false,
                                same_editor_tab: false,
                            },
                            container_name: s.container_name.clone(),
                        },
                        filter_text,
                        score: 0,
                        indices: Vec::new(),
                    }
                })
                .collect();

            if run_id == run_id_counter.load(Ordering::Relaxed) {
                items_setter.set(items);
            }
        });

        self.common
            .proxy
            .get_workspace_symbols(input, move |result| {
                send(result);
            });
    }

    fn get_ssh_hosts(&self) -> imbl::Vector<PaletteItem> {
        let workspaces = self
            .common
            .window_common
            .db
            .recent_workspaces()
            .unwrap_or_default();
        let mut hosts = HashSet::new();
        for workspace in workspaces.iter() {
            if let LapceWorkspaceType::RemoteSSH(host) = &workspace.kind {
                hosts.insert(host.clone());
            }
        }

        hosts
            .iter()
            .map(|host| PaletteItem {
                content: PaletteItemContent::SshHost { host: host.clone() },
                filter_text: host.to_string(),
                score: 0,
                indices: vec![],
            })
            .collect()
    }

    #[cfg(windows)]
    fn get_wsl_hosts(&self) -> imbl::Vector<PaletteItem> {
        use std::{os::windows::process::CommandExt, process};
        // TODO: This should be async, we're stalling UI thread.
        let cmd = process::Command::new("wsl")
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .arg("-l")
            .arg("-v")
            .stdout(process::Stdio::piped())
            .output();

        let distros = if let Ok(proc) = cmd {
            let distros = String::from_utf16(bytemuck::cast_slice(&proc.stdout))
                .unwrap_or_default()
                .lines()
                .skip(1)
                .filter_map(|line| {
                    let line = line.trim_start();
                    // let default = line.starts_with('*');
                    let name = line
                        .trim_start_matches('*')
                        .trim_start()
                        .split(' ')
                        .next()?;
                    Some(name.to_string())
                })
                .collect();

            distros
        } else {
            vec![]
        };

        let workspaces = self
            .common
            .window_common
            .db
            .recent_workspaces()
            .unwrap_or_default();
        let mut hosts = HashSet::new();
        for distro in distros {
            hosts.insert(distro);
        }

        for workspace in workspaces.iter() {
            if let LapceWorkspaceType::RemoteWSL(host) = &workspace.kind {
                hosts.insert(host.host.clone());
            }
        }

        hosts
            .iter()
            .map(|host| PaletteItem {
                content: PaletteItemContent::WslHost {
                    host: crate::workspace::WslHost { host: host.clone() },
                },
                filter_text: host.to_string(),
                score: 0,
                indices: vec![],
            })
            .collect()
    }

    fn set_run_configs(&self, content: String) -> Option<imbl::Vector<PaletteItem>> {
        let Ok(configs) = toml::from_str::<RunDebugConfigs>(&content) else {
            if let Some(path) = self.workspace.path.as_ref() {
                let path = path.join(".lapce").join("run.toml");
                self.common
                    .internal_command
                    .send(InternalCommand::OpenFile { path });
            }
            return None;
        };

        let executed_run_configs = self.executed_run_configs.borrow();
        let mut items = Vec::new();

        for config in &configs.configs {
            items.push((
                executed_run_configs.get(&(RunDebugMode::Run, config.name.clone())),
                PaletteItem {
                    content: PaletteItemContent::RunAndDebug {
                        mode: RunDebugMode::Run,
                        config: config.clone(),
                    },
                    filter_text: format!(
                        "Run {} {} {}",
                        config.name,
                        config.program,
                        config.args.clone().unwrap_or_default().join(" ")
                    ),
                    score: 0,
                    indices: vec![],
                },
            ));
            if config.ty.is_some() {
                items.push((
                    executed_run_configs
                        .get(&(RunDebugMode::Debug, config.name.clone())),
                    PaletteItem {
                        content: PaletteItemContent::RunAndDebug {
                            mode: RunDebugMode::Debug,
                            config: config.clone(),
                        },
                        filter_text: format!(
                            "Debug {} {} {}",
                            config.name,
                            config.program,
                            config.args.clone().unwrap_or_default().join(" ")
                        ),
                        score: 0,
                        indices: vec![],
                    },
                ));
            }
        }

        items.sort_by_key(|(executed, _item)| std::cmp::Reverse(executed.copied()));

        Some(items.into_iter().map(|(_, item)| item).collect())
    }

    fn get_run_configs(
        &self,
        run_id: u64,
        items_setter: WriteSignal<imbl::Vector<PaletteItem>>,
    ) {
        let Some(workspace) = self.common.workspace.path.as_deref() else {
            return;
        };

        let run_toml = workspace.join(".lapce").join("run.toml");
        let (doc, new_doc) = self.main_split.get_doc(run_toml.clone(), None);
        if !new_doc {
            let content = doc.buffer.with_untracked(|b| b.to_string());
            self.set_run_configs(content)
                .map(move |items| items_setter.set(items));
        } else {
            let loaded = doc.loaded;
            let palette = self.clone();
            self.common.scope.create_effect(move |prev_loaded| {
                if prev_loaded == Some(true) {
                    return true;
                }

                let loaded = loaded.get();
                if loaded {
                    let content = doc.buffer.with_untracked(|b| b.to_string());
                    if content.is_empty() {
                        doc.reload(Rope::from(DEFAULT_RUN_TOML), false);
                    }
                    if run_id == palette.run_id_counter.load(Ordering::Relaxed) {
                        palette
                            .set_run_configs(content)
                            .map(move |items| items_setter.set(items));
                    }
                }
                loaded
            });
        }
    }

    fn get_color_themes(&self) -> imbl::Vector<PaletteItem> {
        let config = self.common.config.get_untracked();
        let items = config
            .color_theme_list()
            .iter()
            .map(|name| PaletteItem {
                content: PaletteItemContent::ColorTheme { name: name.clone() },
                filter_text: name.clone(),
                score: 0,
                indices: Vec::new(),
            })
            .collect();
        self.preselect_matching(
            &items,
            &self.common.config.get_untracked().color_theme.name,
        );
        items
    }

    fn get_icon_themes(&self) -> imbl::Vector<PaletteItem> {
        let config = self.common.config.get_untracked();
        let items = config
            .icon_theme_list()
            .iter()
            .map(|name| PaletteItem {
                content: PaletteItemContent::IconTheme { name: name.clone() },
                filter_text: name.clone(),
                score: 0,
                indices: Vec::new(),
            })
            .collect();
        self.preselect_matching(
            &items,
            &self.common.config.get_untracked().icon_theme.name,
        );
        items
    }

    fn get_languages(&self) -> imbl::Vector<PaletteItem> {
        let langs = LapceLanguage::languages();
        let items = langs
            .iter()
            .map(|lang| PaletteItem {
                content: PaletteItemContent::Language {
                    name: lang.to_string(),
                },
                filter_text: lang.to_string(),
                score: 0,
                indices: Vec::new(),
            })
            .collect();
        if let Some(editor) = self.main_split.active_editor.get_untracked() {
            let doc = editor.doc();
            let language =
                doc.syntax().with_untracked(|syntax| syntax.language.name());
            self.preselect_matching(&items, language);
        }
        items
    }

    fn get_line_endings(&self) -> imbl::Vector<PaletteItem> {
        let items = [LineEnding::Lf, LineEnding::CrLf]
            .iter()
            .map(|l| PaletteItem {
                content: PaletteItemContent::LineEnding { kind: *l },
                filter_text: l.as_str().to_string(),
                score: 0,
                indices: Vec::new(),
            })
            .collect();
        if let Some(editor) = self.main_split.active_editor.get_untracked() {
            let doc = editor.doc();
            let line_ending = doc.line_ending();
            self.preselect_matching(&items, line_ending.as_str());
        }
        items
    }

    fn get_scm_references(&self) -> imbl::Vector<PaletteItem> {
        let branches = self.source_control.branches.get_untracked();
        let tags = self.source_control.tags.get_untracked();
        let mut items: imbl::Vector<PaletteItem> = imbl::Vector::new();
        for refs in branches.into_iter() {
            items.push_back(PaletteItem {
                content: PaletteItemContent::SCMReference {
                    name: refs.to_owned(),
                },
                filter_text: refs.to_owned(),
                score: 0,
                indices: Vec::new(),
            });
        }
        for refs in tags.into_iter() {
            items.push_back(PaletteItem {
                content: PaletteItemContent::SCMReference {
                    name: refs.to_owned(),
                },
                filter_text: refs.to_owned(),
                score: 0,
                indices: Vec::new(),
            });
        }
        items
    }

    fn get_terminal_profiles(&self) -> imbl::Vector<PaletteItem> {
        let profiles = self.common.config.get().terminal.profiles.clone();
        let mut items: imbl::Vector<PaletteItem> = imbl::Vector::new();

        for (name, profile) in profiles.into_iter() {
            let uri = match lsp_types::Url::parse(&format!(
                "file://{}",
                profile.workdir.unwrap_or_default().display()
            )) {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::error!("Failed to parse uri: {e}");
                    None
                }
            };

            items.push_back(PaletteItem {
                content: PaletteItemContent::TerminalProfile {
                    name: name.to_owned(),
                    profile: lapce_rpc::terminal::TerminalProfile {
                        name: name.to_owned(),
                        command: profile.command,
                        arguments: profile.arguments,
                        workdir: uri,
                        environment: profile.environment,
                    },
                },
                filter_text: name.to_owned(),
                score: 0,
                indices: Vec::new(),
            });
        }

        items
    }

    fn preselect_matching(&self, items: &imbl::Vector<PaletteItem>, matching: &str) {
        let Some((idx, _)) = items
            .iter()
            .find_position(|item| item.filter_text == matching)
        else {
            return;
        };

        self.preselect_index.set(Some(idx));
    }

    fn select(&self) {
        let index = self.index.get_untracked();
        let items = self.filtered_items.get_untracked();
        self.close();
        if let Some(item) = items.get(index) {
            match &item.content {
                PaletteItemContent::PaletteHelp { cmd } => {
                    let cmd = LapceCommand {
                        kind: CommandKind::Workbench(cmd.clone()),
                        data: None,
                    };

                    self.common.lapce_command.send(cmd);
                }
                PaletteItemContent::File { full_path, .. } => {
                    if self.kind.get_untracked() == PaletteKind::DiffFiles {
                        if let Some(left_path) =
                            self.left_diff_path.try_update(Option::take).flatten()
                        {
                            self.common.internal_command.send(
                                InternalCommand::OpenDiffFiles {
                                    left_path,
                                    right_path: full_path.clone(),
                                },
                            );
                        } else {
                            self.left_diff_path.set(Some(full_path.clone()));
                            self.run(PaletteKind::DiffFiles);
                        }
                    } else {
                        self.common.internal_command.send(
                            InternalCommand::OpenFile {
                                path: full_path.clone(),
                            },
                        );
                    }
                }
                PaletteItemContent::FileChooserEntry {
                    full_path, is_dir, ..
                } => {
                    if *is_dir {
                        self.file_chooser_directory.set(Some(full_path.clone()));
                        self.run(PaletteKind::FileChooser);
                    } else {
                        self.common.internal_command.send(
                            InternalCommand::OpenFile {
                                path: full_path.clone(),
                            },
                        );
                    }
                }
                PaletteItemContent::ConfirmFileChooserEntry {
                    full_path, ..
                } => {
                    let kind = self.workspace.kind.clone();
                    let workspace = LapceWorkspace {
                        kind,
                        path: Some(full_path.clone()),
                        last_open: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs(),
                    };
                    self.common
                        .window_common
                        .window_command
                        .send(WindowCommand::SetWorkspace { workspace });
                }
                PaletteItemContent::Line { line, .. } => {
                    let editor = self.main_split.active_editor.get_untracked();
                    let doc = match editor {
                        Some(editor) => editor.doc(),
                        None => {
                            return;
                        }
                    };
                    let path = doc
                        .content
                        .with_untracked(|content| content.path().cloned());
                    let path = match path {
                        Some(path) => path,
                        None => return,
                    };
                    self.common.internal_command.send(
                        InternalCommand::JumpToLocation {
                            location: EditorLocation {
                                path,
                                position: Some(EditorPosition::Line(*line)),
                                scroll_offset: None,
                                ignore_unconfirmed: false,
                                same_editor_tab: false,
                            },
                        },
                    );
                }
                PaletteItemContent::Command { cmd } => {
                    self.common.lapce_command.send(cmd.clone());
                }
                PaletteItemContent::Workspace { workspace } => {
                    self.common.window_common.window_command.send(
                        WindowCommand::SetWorkspace {
                            workspace: workspace.clone(),
                        },
                    );
                }
                PaletteItemContent::Reference { location, .. } => {
                    self.common.internal_command.send(
                        InternalCommand::JumpToLocation {
                            location: location.clone(),
                        },
                    );
                }
                PaletteItemContent::SshHost { host } => {
                    self.common.window_common.window_command.send(
                        WindowCommand::SetWorkspace {
                            workspace: LapceWorkspace {
                                kind: LapceWorkspaceType::RemoteSSH(host.clone()),
                                path: None,
                                last_open: 0,
                            },
                        },
                    );
                }
                #[cfg(windows)]
                PaletteItemContent::WslHost { host } => {
                    self.common.window_common.window_command.send(
                        WindowCommand::SetWorkspace {
                            workspace: LapceWorkspace {
                                kind: LapceWorkspaceType::RemoteWSL(host.clone()),
                                path: None,
                                last_open: 0,
                            },
                        },
                    );
                }
                PaletteItemContent::DocumentSymbol { range, .. } => {
                    let editor = self.main_split.active_editor.get_untracked();
                    let doc = match editor {
                        Some(editor) => editor.doc(),
                        None => {
                            return;
                        }
                    };
                    let path = doc
                        .content
                        .with_untracked(|content| content.path().cloned());
                    let path = match path {
                        Some(path) => path,
                        None => return,
                    };
                    self.common.internal_command.send(
                        InternalCommand::JumpToLocation {
                            location: EditorLocation {
                                path,
                                position: Some(EditorPosition::Position(
                                    range.start,
                                )),
                                scroll_offset: None,
                                ignore_unconfirmed: false,
                                same_editor_tab: false,
                            },
                        },
                    );
                }
                PaletteItemContent::WorkspaceSymbol { location, .. } => {
                    self.common.internal_command.send(
                        InternalCommand::JumpToLocation {
                            location: location.clone(),
                        },
                    );
                }
                PaletteItemContent::RunAndDebug { mode, config } => {
                    self.common.internal_command.send(
                        InternalCommand::RunAndDebug {
                            mode: *mode,
                            config: config.clone(),
                        },
                    );
                }
                PaletteItemContent::ColorTheme { name } => self
                    .common
                    .internal_command
                    .send(InternalCommand::SetColorTheme {
                        name: name.clone(),
                        save: true,
                    }),
                PaletteItemContent::IconTheme { name } => self
                    .common
                    .internal_command
                    .send(InternalCommand::SetIconTheme {
                        name: name.clone(),
                        save: true,
                    }),
                PaletteItemContent::Language { name } => {
                    let editor = self.main_split.active_editor.get_untracked();
                    let doc = match editor {
                        Some(editor) => editor.doc(),
                        None => {
                            return;
                        }
                    };
                    if name.is_empty() || name.to_lowercase().eq("plain text") {
                        doc.set_syntax(Syntax::plaintext())
                    } else {
                        let lang = match LapceLanguage::from_name(name) {
                            Some(v) => v,
                            None => return,
                        };
                        doc.set_language(lang);
                    }
                    doc.trigger_syntax_change(None);
                }
                PaletteItemContent::LineEnding { kind } => {
                    let Some(editor) = self.main_split.active_editor.get_untracked()
                    else {
                        return;
                    };
                    let doc = editor.doc();

                    doc.buffer.update(|buffer| {
                        buffer.set_line_ending(*kind);
                    });
                }
                PaletteItemContent::SCMReference { name } => {
                    self.common
                        .lapce_command
                        .send(crate::command::LapceCommand {
                        kind: CommandKind::Workbench(
                            crate::command::LapceWorkbenchCommand::CheckoutReference,
                        ),
                        data: Some(serde_json::json!(name.to_owned())),
                    });
                }
                PaletteItemContent::TerminalProfile { name: _, profile } => self
                    .common
                    .internal_command
                    .send(InternalCommand::NewTerminal {
                        profile: Some(profile.to_owned()),
                    }),
            }
        } else if self.kind.get_untracked() == PaletteKind::SshHost {
            let input = self.input.with_untracked(|input| input.clone());
            let ssh = SshHost::from_string(&input);
            self.common.window_common.window_command.send(
                WindowCommand::SetWorkspace {
                    workspace: LapceWorkspace {
                        kind: LapceWorkspaceType::RemoteSSH(ssh),
                        path: None,
                        last_open: 0,
                    },
                },
            );
        }
    }

    /// Update the preview for the currently active palette item, if it has one.
    fn preview(&self, filtered_items: imbl::Vector<PaletteItem>, index: usize) {
        // TODO: Is it really needed? Preview is clsoed when items or kind change
        // and this results in setting filtered_items to empty => no previw.
        if self.kind.get_untracked() == PaletteKind::Inactive {
            return;
        }

        if let Some(item) = filtered_items.get(index) {
            match &item.content {
                PaletteItemContent::PaletteHelp { .. } => {}
                PaletteItemContent::File { .. } => {}
                PaletteItemContent::FileChooserEntry { .. } => {}
                PaletteItemContent::ConfirmFileChooserEntry { .. } => {}
                PaletteItemContent::Line { line, .. } => {
                    self.has_preview.set(true);
                    let editor = self.main_split.active_editor.get_untracked();
                    let doc = match editor {
                        Some(editor) => editor.doc(),
                        None => {
                            return;
                        }
                    };
                    let path = doc
                        .content
                        .with_untracked(|content| content.path().cloned());
                    let path = match path {
                        Some(path) => path,
                        None => return,
                    };
                    self.preview_editor.update_doc(doc);
                    self.preview_editor.go_to_location(
                        EditorLocation {
                            path,
                            position: Some(EditorPosition::Line(*line)),
                            scroll_offset: None,
                            ignore_unconfirmed: false,
                            same_editor_tab: false,
                        },
                        false,
                        None,
                    );
                }
                PaletteItemContent::Command { .. } => {}
                PaletteItemContent::Workspace { .. } => {}
                PaletteItemContent::RunAndDebug { .. } => {}
                PaletteItemContent::SshHost { .. } => {}
                #[cfg(windows)]
                PaletteItemContent::WslHost { .. } => {}
                PaletteItemContent::Language { .. } => {}
                PaletteItemContent::LineEnding { .. } => {}
                PaletteItemContent::Reference { location, .. } => {
                    self.has_preview.set(true);
                    let (doc, new_doc) =
                        self.main_split.get_doc(location.path.clone(), None);
                    self.preview_editor.update_doc(doc);
                    self.preview_editor.go_to_location(
                        location.clone(),
                        new_doc,
                        None,
                    );
                }
                PaletteItemContent::DocumentSymbol { range, .. } => {
                    self.has_preview.set(true);
                    let editor = self.main_split.active_editor.get_untracked();
                    let doc = match editor {
                        Some(editor) => editor.doc(),
                        None => {
                            return;
                        }
                    };
                    let path = doc
                        .content
                        .with_untracked(|content| content.path().cloned());
                    let path = match path {
                        Some(path) => path,
                        None => return,
                    };
                    self.preview_editor.update_doc(doc);
                    self.preview_editor.go_to_location(
                        EditorLocation {
                            path,
                            position: Some(EditorPosition::Position(range.start)),
                            scroll_offset: None,
                            ignore_unconfirmed: false,
                            same_editor_tab: false,
                        },
                        false,
                        None,
                    );
                }
                PaletteItemContent::WorkspaceSymbol { location, .. } => {
                    self.has_preview.set(true);
                    let (doc, new_doc) =
                        self.main_split.get_doc(location.path.clone(), None);
                    self.preview_editor.update_doc(doc);
                    self.preview_editor.go_to_location(
                        location.clone(),
                        new_doc,
                        None,
                    );
                }
                PaletteItemContent::ColorTheme { name } => self
                    .common
                    .internal_command
                    .send(InternalCommand::SetColorTheme {
                        name: name.clone(),
                        save: false,
                    }),
                PaletteItemContent::IconTheme { name } => self
                    .common
                    .internal_command
                    .send(InternalCommand::SetIconTheme {
                        name: name.clone(),
                        save: false,
                    }),
                PaletteItemContent::SCMReference { .. } => {}
                PaletteItemContent::TerminalProfile { .. } => {}
            }
        }
    }

    /// Cancel the palette, doing cleanup specific to the palette kind.
    fn cancel(&self) {
        if let PaletteKind::ColorTheme | PaletteKind::IconTheme =
            self.kind.get_untracked()
        {
            // TODO(minor): We don't really need to reload the *entire config* here!
            self.common
                .internal_command
                .send(InternalCommand::ReloadConfig);
        }

        self.left_diff_path.set(None);
        self.close();
    }

    /// Close the palette, reverting focus back to the workbench.
    fn close(&self) {
        Effect::batch(|| {
            if self.common.focus.get_untracked() == Focus::Palette {
                self.common.focus.set(Focus::Workbench);
            }
            self.kind.set(PaletteKind::Inactive);
            self.input.update(|input| input.clear());
        });
    }

    /// Move to the next entry in the palette list, wrapping around if needed.
    fn next(&self) {
        let index = self.index.get_untracked();
        let len = self.filtered_items.with_untracked(|i| i.len());
        let new_index = Movement::Down.update_index(index, len, 1, true);
        self.index.set(new_index);
    }

    /// Move to the previous entry in the palette list, wrapping around if needed.
    fn previous(&self) {
        let index = self.index.get_untracked();
        let len = self.filtered_items.with_untracked(|i| i.len());
        let new_index = Movement::Up.update_index(index, len, 1, true);
        self.index.set(new_index);
    }

    fn next_page(&self) {
        // TODO: implement
    }

    fn previous_page(&self) {
        // TODO: implement
    }

    fn run_focus_command(&self, cmd: &FocusCommand) -> CommandExecuted {
        match cmd {
            FocusCommand::ModalClose => {
                self.cancel();
            }
            FocusCommand::ListNext => {
                self.next();
            }
            FocusCommand::ListNextPage => {
                self.next_page();
            }
            FocusCommand::ListPrevious => {
                self.previous();
            }
            FocusCommand::ListPreviousPage => {
                self.previous_page();
            }
            FocusCommand::ListSelect => {
                self.select();
            }
            _ => return CommandExecuted::No,
        }
        CommandExecuted::Yes
    }

    fn filter_items(
        run_id: Arc<AtomicU64>,
        current_run_id: u64,
        input: &str,
        items: imbl::Vector<PaletteItem>,
        matcher: &mut nucleo::Matcher,
    ) -> Option<imbl::Vector<PaletteItem>> {
        if input.is_empty() {
            return Some(items);
        }

        let pattern = nucleo::pattern::Pattern::parse(
            input,
            nucleo::pattern::CaseMatching::Ignore,
            nucleo::pattern::Normalization::Smart,
        );

        // NOTE: We collect into a Vec to sort as we are hitting a worst-case behavior in
        // `imbl::Vector` that can lead to a stack overflow!
        let mut filtered_items = Vec::new();
        let mut indices = Vec::new();
        let mut filter_text_buf = Vec::new();
        for i in &items {
            // If the run id has ever changed, then we'll just bail out of this filtering to avoid
            // wasting effort. This would happen, for example, on the user continuing to type.
            if run_id.load(std::sync::atomic::Ordering::Acquire) != current_run_id {
                return None;
            }

            indices.clear();
            filter_text_buf.clear();
            let filter_text = Utf32Str::new(&i.filter_text, &mut filter_text_buf);
            if let Some(score) = pattern.indices(filter_text, matcher, &mut indices)
            {
                let mut item = i.clone();
                item.score = score;
                item.indices = indices.iter().map(|i| *i as usize).collect();
                filtered_items.push(item);
            }
        }

        filtered_items.sort_by(|a, b| {
            let order = b.score.cmp(&a.score);
            match order {
                std::cmp::Ordering::Equal => a.filter_text.cmp(&b.filter_text),
                _ => order,
            }
        });

        if run_id.load(std::sync::atomic::Ordering::Acquire) != current_run_id {
            return None;
        }
        Some(filtered_items.into())
    }

    fn update_process(
        run_id: Arc<AtomicU64>,
        receiver: Receiver<(u64, String, imbl::Vector<PaletteItem>, Option<usize>)>,
        filtered_items_setter: SyncWriteSignal<imbl::Vector<PaletteItem>>,
        index_setter: SyncWriteSignal<usize>,
    ) {
        fn receive_batch(
            receiver: &Receiver<(
                u64,
                String,
                imbl::Vector<PaletteItem>,
                Option<usize>,
            )>,
        ) -> Result<(u64, String, imbl::Vector<PaletteItem>, Option<usize>)>
        {
            let mut update = receiver.recv()?;
            loop {
                match receiver.try_recv() {
                    Ok(val) => update = val,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            Ok(update)
        }

        let mut matcher =
            nucleo::Matcher::new(nucleo::Config::DEFAULT.match_paths());
        loop {
            if let Ok((current_run_id, input, items, preselect_index)) =
                receive_batch(&receiver)
            {
                if let Some(filtered_items) = Self::filter_items(
                    run_id.clone(),
                    current_run_id,
                    &input,
                    items,
                    &mut matcher,
                ) {
                    // Use writer to make sure that update for index and items is sent simultaneously
                    let mut items_writer = filtered_items_setter.write();
                    let mut index_writer = index_setter.write();

                    *items_writer = filtered_items;
                    *index_writer = preselect_index.unwrap_or_default();
                }
            } else {
                return;
            }
        }
    }
}

impl KeyPressFocus for PaletteData {
    fn get_mode(&self) -> lapce_core::mode::Mode {
        Mode::Insert
    }

    fn check_condition(
        &self,
        condition: crate::keypress::condition::Condition,
    ) -> bool {
        matches!(
            condition,
            Condition::ListFocus | Condition::PaletteFocus | Condition::ModalFocus
        )
    }

    fn run_command(
        &self,
        command: &crate::command::LapceCommand,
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
                // TODO: Need to set up proper event filter to hook into event propagation
                // before they get to the text_input.
                // self.input_editor.run_command(command, count, mods);
            }
            CommandKind::MotionMode(_) => {}
        }
        CommandExecuted::Yes
    }

    fn receive_char(&self, _c: &str) {
        // TODO:
        // self.input_editor.receive_char(c);
    }
}
