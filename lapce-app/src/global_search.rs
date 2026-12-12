use std::{ops::Range, path::PathBuf, rc::Rc};

use floem::{
    ext_event::create_ext_action,
    prelude::Modifiers,
    reactive::{Effect, RwSignal, Scope, SignalGet, SignalUpdate, SignalWith},
    views::VirtualVector,
};
use indexmap::IndexMap;
use lapce_core::mode::Mode;
use lapce_rpc::proxy::{ProxyResponse, SearchMatch};

use crate::{
    command::CommandExecuted,
    keypress::{KeyPressFocus, condition::Condition},
    main_split::MainSplitData,
    window_tab::CommonData,
};

#[derive(Clone)]
pub struct SearchMatchData {
    pub expanded: RwSignal<bool>,
    pub matches: RwSignal<imbl::Vector<SearchMatch>>,
}

#[derive(Clone, Debug)]
pub struct GlobalSearchData {
    pub search_term: RwSignal<String>,
    pub search_result: RwSignal<IndexMap<PathBuf, SearchMatchData>>,
    pub main_split: MainSplitData,
    pub common: Rc<CommonData>,
}

impl KeyPressFocus for GlobalSearchData {
    fn get_mode(&self) -> Mode {
        Mode::Insert
    }

    fn check_condition(&self, condition: Condition) -> bool {
        matches!(condition, Condition::PanelFocus)
    }

    fn run_command(
        &self,
        _command: &crate::command::LapceCommand,
        _count: Option<usize>,
        _mods: Modifiers,
    ) -> CommandExecuted {
        // TODO: Should focus command be handled like in palette?
        //  I.e. handle run_focus_command which moves to the next / previous item and potentially
        // expands / collapses results.
        // match &command.kind {
        //     CommandKind::Workbench(_) => {}
        //     CommandKind::Scroll(_) => {}
        //     CommandKind::Focus(_) => {}
        //     CommandKind::Edit(_)
        //     | CommandKind::Move(_)
        //     | CommandKind::MultiSelection(_) => {
        //         // return self.editor.run_command(command, count, mods);
        //     }
        //     CommandKind::MotionMode(_) => {}
        // }
        CommandExecuted::No
    }

    fn receive_char(&self, _c: &str) {
        // self.editor.receive_char(c);
    }
}

impl VirtualVector<(PathBuf, SearchMatchData)> for GlobalSearchData {
    fn total_len(&self) -> usize {
        self.search_result.with(|result| {
            result
                .iter()
                .map(|(_, data)| {
                    if data.expanded.get() {
                        data.matches.with(|m| m.len()) + 1
                    } else {
                        1
                    }
                })
                .sum()
        })
    }

    fn slice(
        &self,
        _range: Range<usize>,
    ) -> impl Iterator<Item = (PathBuf, SearchMatchData)> {
        self.search_result.get().into_iter()
    }
}

impl GlobalSearchData {
    pub fn new(cx: Scope, main_split: MainSplitData) -> Self {
        // TODO: It's strange to keep common both directly and via main_split...
        let common = main_split.common.clone();

        let global_search = Self {
            search_term: Default::default(),
            search_result: Default::default(),
            main_split,
            common,
        };

        cx.enter(|| {
            Effect::new({
                let global_search = global_search.clone();
                let pattern = global_search.search_term.read_only();

                move |_| {
                    let pattern = pattern.get();
                    if pattern.is_empty() {
                        global_search.search_result.update(|r| r.clear());
                        return;
                    }
                    let case_sensitive =
                        global_search.common.find.case_sensitive(true);
                    let whole_word = global_search.common.find.whole_words.get();
                    let is_regex = global_search.common.find.is_regex.get();
                    let send = {
                        let global_search = global_search.clone();
                        create_ext_action(cx, move |result| {
                            if let Ok(ProxyResponse::GlobalSearchResponse {
                                matches,
                            }) = result
                            {
                                global_search.update_matches(matches);
                            }
                        })
                    };
                    global_search.common.proxy.global_search(
                        pattern,
                        case_sensitive,
                        whole_word,
                        is_regex,
                        move |result| {
                            send(result);
                        },
                    );
                }
            });

            Effect::new({
                let main_split = global_search.main_split.clone();
                let global_search_term = global_search.search_term.read_only();
                move |initial| {
                    if initial.is_some() {
                        main_split.set_find_pattern(Some(global_search_term.get()));
                    }
                }
            });
        });

        global_search
    }

    fn update_matches(&self, matches: IndexMap<PathBuf, Vec<SearchMatch>>) {
        let current = self.search_result.get_untracked();

        self.search_result.set(
            matches
                .into_iter()
                .map(|(path, matches)| {
                    let match_data =
                        current.get(&path).cloned().unwrap_or_else(|| {
                            SearchMatchData {
                                expanded: self.common.scope.create_rw_signal(true),
                                matches: self
                                    .common
                                    .scope
                                    .create_rw_signal(imbl::Vector::new()),
                            }
                        });

                    match_data.matches.set(matches.into());

                    (path, match_data)
                })
                .collect(),
        );
    }
}
