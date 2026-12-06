use super::*;

#[derive(IntoElement)]
pub(super) struct DesignGridInput {
    pub(super) state: Entity<InputState>,
    pub(super) id: ElementId,
    pub(super) accent: Hsla,
}

impl RenderOnce for DesignGridInput {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focused = self.state.read(cx).focus_handle(cx).is_focused(window);
        Input::new(&self.state)
            .id(self.id)
            .size_full()
            .p_0()
            .appearance(false)
            .bordered(false)
            .border_1()
            .border_color(if focused {
                self.accent
            } else {
                transparent_black()
            })
            .text_size(px(12.))
    }
}

#[derive(Clone)]
pub(super) struct DesignTypeMenu {
    pub(super) editor: EntityId,
    initial: String,
    pub(super) highlighted: Option<usize>,
    pub(super) scroll: ScrollHandle,
}

impl DesignTypeMenu {
    pub(super) fn new(input: &Entity<InputState>, cx: &App) -> Self {
        Self {
            editor: input.entity_id(),
            initial: input.read(cx).value().to_string(),
            highlighted: None,
            scroll: ScrollHandle::new(),
        }
    }

    fn options(&self, kind: mock::DbKind, value: &str) -> Vec<&'static str> {
        let types = design_type_candidates(kind);
        if value == self.initial {
            return types.to_vec();
        }
        let query = value.trim().to_ascii_lowercase();
        let mut matches: Vec<_> = types
            .iter()
            .copied()
            .filter(|name| name.to_ascii_lowercase().contains(&query))
            .collect();
        matches.sort_by_key(|name| !name.to_ascii_lowercase().starts_with(&query));
        matches
    }
}

impl DaroApp {
    fn design_type_menu_mut(&mut self, did: u64) -> Option<&mut Option<DesignTypeMenu>> {
        self.opened
            .iter_mut()
            .find(|tab| tab.did == did)?
            .dstate
            .as_mut()
            .map(|ds| &mut ds.type_menu)
    }

    pub(super) fn set_design_type_menu(
        &mut self,
        did: u64,
        input: &Entity<InputState>,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.design_type_menu_mut(did) else {
            return;
        };
        let same = slot
            .as_ref()
            .is_some_and(|menu| menu.editor == input.entity_id());
        if open && !same {
            *slot = Some(DesignTypeMenu::new(input, cx));
            cx.notify();
        } else if !open && same {
            *slot = None;
            cx.notify();
        }
    }

    fn design_move_type_option(
        &mut self,
        did: u64,
        count: usize,
        down: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.design_type_menu_mut(did).and_then(Option::as_mut) else {
            return;
        };
        if count == 0 {
            return;
        }
        let row = match (menu.highlighted, down) {
            (Some(row), true) => (row + 1).min(count - 1),
            (Some(row), false) => row.saturating_sub(1),
            (None, true) => 0,
            (None, false) => count - 1,
        };
        menu.highlighted = Some(row);
        menu.scroll.scroll_to_item(row);
        cx.notify();
    }

    fn design_choose_type(
        &mut self,
        did: u64,
        input: &Entity<InputState>,
        ty: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_design_type_menu(did, input, false, cx);
        if let Some(ty) = ty {
            input.update(cx, |state, cx| state.replace_all(ty, window, cx));
        }
    }

    pub(super) fn design_type_input(
        &self,
        cell: Stateful<Div>,
        tab: &OpenTab,
        kind: mock::DbKind,
        row: usize,
        width: f32,
        input: &Entity<InputState>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let did = tab.did;
        let p = self.pal();
        let selection = to_hsla(p.selection);
        let hover = to_hsla(p.hover);
        let menu = tab
            .dstate
            .as_ref()
            .and_then(|ds| ds.type_menu.as_ref())
            .filter(|menu| menu.editor == input.entity_id());
        let trigger_input = input.clone();
        let cell = cell.child(
            h_flex()
                .size_full()
                .child(div().h_full().flex_1().min_w_0().child(DesignGridInput {
                    state: input.clone(),
                    id: rid(&format!("dinput/{row}/6")),
                    accent: to_hsla(p.accent),
                }))
                .child(
                    div()
                        .id(rid(&format!("dtype-trigger/{row}")))
                        .aria_label("选择字段类型")
                        .w(px(15.))
                        .h_full()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            trigger_input.update(cx, |state, cx| {
                                state.focus_handle(cx).focus(window, cx);
                                state.select_all(window, cx);
                            });
                            this.set_design_type_menu(did, &trigger_input, true, cx);
                        }))
                        .child(
                            Icon::new(ZedIcon::ChevronDown)
                                .with_size(px(10.))
                                .text_color(to_hsla(p.muted_foreground)),
                        )
                        .test_support(),
                ),
        );
        let Some(menu) = menu else { return cell };
        let options = menu.options(kind, &input.read(cx).value());
        let count = options.len();
        let keyboard_options = options.clone();
        let cancel_input = input.clone();
        let enter_input = input.clone();
        let list = v_flex()
            .id(rid(&format!("dtype-list/{row}")))
            .max_h(px(192.))
            .overflow_y_scroll()
            .track_scroll(&menu.scroll)
            .when(options.is_empty(), |s| {
                s.child(
                    div()
                        .p(px(6.))
                        .text_color(to_hsla(p.muted_foreground))
                        .child("无匹配类型"),
                )
            })
            .children(options.into_iter().enumerate().map(|(idx, ty)| {
                let input = input.clone();
                div()
                    .id(rid(&format!("dtype-option/{row}/{ty}")))
                    .h(px(22.))
                    .flex_none()
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .when(menu.highlighted == Some(idx), |s| s.bg(selection))
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.design_choose_type(did, &input, Some(ty), window, cx);
                        cx.stop_propagation();
                    }))
                    .test_support()
                    .child(ty)
            }));
        cell.capture_action(
            cx.listener(move |this, _: &input_actions::MoveDown, _, cx| {
                this.design_move_type_option(did, count, true, cx);
                cx.stop_propagation();
            }),
        )
        .capture_action(cx.listener(move |this, _: &input_actions::MoveUp, _, cx| {
            this.design_move_type_option(did, count, false, cx);
            cx.stop_propagation();
        }))
        .capture_action(
            cx.listener(move |this, _: &input_actions::Enter, window, cx| {
                let selected = this
                    .design_type_menu_mut(did)
                    .and_then(|menu| menu.as_ref())
                    .and_then(|menu| menu.highlighted)
                    .and_then(|row| keyboard_options.get(row).copied());
                this.design_choose_type(did, &enter_input, selected, window, cx);
                cx.stop_propagation();
            }),
        )
        .capture_action(cx.listener(move |this, _: &input_actions::Escape, _, cx| {
            this.set_design_type_menu(did, &cancel_input, false, cx);
            cx.stop_propagation();
        }))
        .child(
            div().absolute().top(px(D_ROW_EXTENT)).left_0().child(
                deferred(
                    anchored().snap_to_window_with_margin(px(4.)).child(
                        div()
                            .w(px(width.max(135.)))
                            .bg(to_hsla(p.background))
                            .border_1()
                            .border_color(to_hsla(p.border))
                            .shadow_md()
                            .text_size(px(12.))
                            .text_color(to_hsla(p.foreground))
                            .occlude()
                            .child(list),
                    ),
                )
                .with_priority(gpui_kit::base::POPUP_PRIORITY),
            ),
        )
    }
}
