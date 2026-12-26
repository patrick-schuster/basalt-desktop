use super::{shell::*, *};
use basalt_desktop::chat::{edit_key, held};
/// What a conversation says as a whole: that a step waits for an answer, and how full the context is.
pub(super) struct Read {
    waits: bool,
    usage: Option<basalt_desktop::context_usage::Usage>,
}
fn message_action(name: &'static str) -> Div {
    row()
        .size(px(28.))
        .justify_center()
        .rounded(px(7.))
        .text_color(rgb(0x5f6268))
        .hover(|d| d.bg(rgb(CARD)).text_color(rgb(0xe9eaec)))
        .group("message-action")
        .child(
            icon(name)
                .size(px(16.))
                .text_color(rgb(0x5f6268))
                .group_hover("message-action", |d| d.text_color(rgb(0xe9eaec))),
        )
}
/// Names an icon under a message while the pointer rests on it.
fn named(icon: Stateful<Div>, name: &'static str) -> Stateful<Div> {
    icon.debug_selector(move || format!("message-{name}")).tooltip(move |_, cx| cx.new(|_| Tip(name.into())).into())
}
fn composer_submit(cx: &Cx, salty: bool, ready: bool, streaming: bool) -> AnyElement {
    let id = if salty { "salty-submit" } else { "send" };
    let (symbol, ink, fill) = if streaming {
        ("stop", 0xe9eaec, 0x1e1f23)
    } else if ready {
        ("up", 0x111111, ACCENT)
    } else {
        ("up", 0x74777e, 0x1e1f23)
    };
    let face = row()
        .size(px(32.))
        // Keep each composer’s original input bounds and button center.
        .m(px(if salty { -2. } else { 2. }))
        .flex_none()
        .justify_center()
        .rounded_full()
        .bg(rgb(fill))
        .child(icon(symbol).size(px(16.)).text_color(rgb(ink)))
        .measure(id, cx);
    if ready || streaming {
        action(cx, id, face, move |s| if s.conv(salty).streaming { s.stop(salty) } else { s.send(salty) })
            .into_any_element()
    } else {
        face.into_any_element()
    }
}

// Only the display text lives here. The engine's identifiers pass through unchanged.
fn effort_copy(id: &str) -> (String, &'static str) {
    let (name, description) = match id {
        "max" => ("Maximum", "Thinks as deeply as possible"),
        "xhigh" => ("Extra high", "Explores complex problems in depth"),
        "high" => ("High", "Takes time for harder questions"),
        "medium" => ("Medium", "Balances speed and depth"),
        "low" => ("Low", "Keeps reasoning brief"),
        "minimal" => ("Minimal", "Does a quick check"),
        "none" => ("Off", "Answers without a thinking step"),
        _ => {
            let words = id.replace(['_', '-'], " ");
            let mut chars = words.chars();
            let name = match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => "Custom".to_owned(),
            };
            return (name, "Uses the model’s own thinking level");
        }
    };
    (name.to_owned(), description)
}

fn composer_trigger(symbol: &'static str, title: &str) -> Div {
    composer_button(symbol, title, if title.is_empty() { 0x5f6268 } else { SOFT })
}
fn composer_button(symbol: &'static str, title: &str, ink: u32) -> Div {
    let add = title.is_empty();
    row()
        .group("compose-trigger")
        .h(px(32.))
        .min_w(px(32.))
        .justify_center()
        .flex_none()
        .gap(px(6.))
        .px(px(if add { 8. } else { 10. }))
        .rounded(px(8.))
        .hover(|d| d.bg(rgb(0x1e1f23)))
        .child(
            icon(symbol)
                .size(px(16.))
                .text_color(rgb(ink))
                .group_hover("compose-trigger", |d| d.text_color(rgb(0xe9eaec))),
        )
        .when(!add, |d| {
            d.child(
                label(title.to_owned(), 13., ink)
                    .line_height(px(20.15))
                    .max_w(px(140.))
                    .truncate()
                    .group_hover("compose-trigger", |d| d.text_color(rgb(0xe9eaec))),
            )
        })
}
impl Desktop {
    pub fn turn(&self, salty: bool, i: usize, end: usize, width: f32, cx: &Cx) -> Div {
        let c = self.s.conv(salty);
        let t = &c.turns[i];
        let mine = t["role"] == "user";
        let content =
            if mine { text(&t["content"]) } else { markdown::split(text(&t["reasoning"]), text(&t["content"])).1 }
                .to_owned();
        let mut d =
            col().group("turn").w_full().flex_none().gap(px(if salty { 4. } else { 6. })).when(mine, |d| d.items_end());
        if mine && !list(&t["files"]).is_empty() {
            d = d.child(attachments::sent(list(&t["files"]), &format!("{}-{i}", c.id), cx))
        }
        if mine && c.edit == Some(i) {
            let key = edit_key(salty);
            return d.child(div().w_full().child(self.field(key))).child(
                row()
                    .flex_wrap()
                    .child(label("Sending again replaces the reply and everything after it.", 13., SOFT))
                    .child(action(cx, ("cancel-edit", salty as usize), control("", "Cancel"), move |s| {
                        s.cancel_edit(salty)
                    }))
                    .child(if self.s.can_edit_send(salty) {
                        action(cx, ("submit-edit", salty as usize), control("", "Send"), move |s| s.submit_edit(salty))
                            .into_any_element()
                    } else {
                        label("Send", 14., SOFT).into_any_element()
                    }),
            );
        }
        if !content.is_empty() || mine || t["error"].is_string() || t["stopped"] == true {
            d = d
                .child(if mine {
                    label(content.clone(), if salty { 14. } else { 15. }, 0xe9eaec)
                        .max_w(relative(if salty { 0.85 } else { 0.86 }))
                        .bg(rgb(0x1e1f23))
                        .px(px(if salty { 12. } else { 16. }))
                        .py(px(if salty { 8. } else { 10. }))
                        .rounded(px(if salty { 12. } else { 14. }))
                        .when(salty && i == 0, |d| d.measure("salty-question", cx))
                        .when(salty, |d| d.line_height(px(21.7)))
                } else {
                    let live = c.streaming && i + 1 == c.turns.len();
                    self.reply_body(salty, i, &content, live, width, cx)
                })
                // Keep previous replies and the final line stationary when actions reappear.
                .when(!mine && c.streaming, |d| d.child(div().h(px(32.)).flex_none()))
                .when(mine || !c.streaming, |d| {
                    d.child(
                        row()
                            .when(!mine && i + 1 == c.turns.len(), |d| {
                                d.measure(if salty { "salty-last-actions" } else { "chat-last-actions" }, cx)
                            })
                            .opacity(0.)
                            .group_hover("turn", |d| d.opacity(1.))
                            .gap(px(2.))
                            .when(mine && (salty || (!c.streaming && c.queued.is_none())), |d| {
                                let edit = action(
                                    cx,
                                    (if salty { "salty-edit" } else { "edit" }, i),
                                    message_action("edit"),
                                    move |s| s.begin_edit(salty, i),
                                );
                                d.child(named(edit, "Edit"))
                            })
                            .child(named(
                                message_action("copy")
                                    .id((if salty { "salty-copy" } else { "copy" }, i))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(cx.listener(move |ui, _, _, cx| {
                                        ui.copy_text(content.clone(), "Copied.", cx);
                                    })),
                                "Copy",
                            ))
                            .when(!mine && !c.streaming && c.queued.is_none(), |d| {
                                let retry = action(
                                    cx,
                                    (if salty { "salty-regen" } else { "regen" }, i),
                                    control("redo", ""),
                                    move |s| s.regenerate(salty, i),
                                );
                                d.child(named(retry, "Retry"))
                            })
                            .when(!mine && !salty && !c.streaming, |d| {
                                let branch = action(cx, ("branch", i), control("fork", ""), move |s| {
                                    s.post(
                                        "/a/v1/chats",
                                        json!({"folder":s.chat.folder,"turns":&s.chat.turns[..end]}),
                                        |s, v| s.open_chat(text(&v["id"]).to_owned()),
                                    )
                                });
                                d.child(named(branch, "Branch: opens a copy of the chat up to here"))
                            })
                            // Salty's replies have their speed on a line of its own.
                            .when(!salty, |d| d.child(label(text(&t["stats"]).to_owned(), 12., SOFT))),
                    )
                });
        }
        d.when(!mine && i + 1 == c.turns.len(), |d| d.measure(if salty { "salty-last" } else { "chat-last" }, cx))
            .when(t["error"].is_string(), |d| d.child(label(text(&t["error"]).to_owned(), 14., RED)))
            .when(t["stopped"] == true, |d| d.child(label("Stopped", 13., SOFT)))
    }
    fn approval(&self, pending: &[&V], salty: bool, cx: &Cx) -> Div {
        use basalt_desktop::approvals::{prefix_key, reason_key};
        let p = pending[0];
        let a = &self.s.conv(salty).approval;
        let id = text(&p["id"]).to_owned();
        let reject = id.clone();
        let always = id.clone();
        let edit = p["kind"] == "edit";
        let title = |v: &V| {
            if v["kind"] != "edit" {
                "Wants to run a command"
            } else if v["create"] == true {
                "Wants to create a file"
            } else {
                "Wants to change a file"
            }
        };
        let mut body = col()
            .gap(px(8.))
            .p(px(14.))
            .bg(rgb(CARD))
            .rounded_md()
            .child(
                row()
                    .gap(px(8.))
                    .child(icon("hand"))
                    .child(label(title(p), 14., FG).font_family("BasaltSemibold"))
                    .when(pending.len() > 1, |d| d.child(label(format!("1 of {}", pending.len()), 13., SOFT)))
                    .child(div().flex_1())
                    .child(label("Waiting for you", 13., 0xd9a35a).debug_selector(|| "approval-waiting".into())),
            )
            .when(edit, |d| {
                d.child(
                    row()
                        .gap(px(8.))
                        .child(
                            label(text(&p["path"]).to_owned(), 13., FG).font_family("Geist Mono").truncate().flex_1(),
                        )
                        .child(label(format!("+{}", number(&p["added"])), 13., GREEN))
                        .child(label(format!("-{}", number(&p["removed"])), 13., RED)),
                )
            })
            .child(
                scroll(if salty { "salty-approval" } else { "approval" })
                    .flex_initial()
                    .max_h(px(170.))
                    .child(code_block(text(&p[if edit { "diff" } else { "command" }]))),
            );
        if a.sending {
            body = body.child(label("Sending decision", 14., SOFT));
        } else {
            let actions = row()
                .gap(px(6.))
                .flex_wrap()
                .child(button(cx, "Allow once", move |s| s.decide(salty, id.clone(), true, None)))
                .when(!edit && !text(&p["prefix"]).is_empty(), |d| {
                    d.child(button(cx, "Allow always", move |s| {
                        s.decide(salty, always.clone(), true, Some(s.field(prefix_key(salty)).to_owned()))
                    }))
                    .child(div().flex_1().min_w(px(110.)).child(self.field(prefix_key(salty))))
                })
                .when(!a.denying, |d| d.child(button(cx, "Deny", move |s| s.begin_denial(salty, &reject))));
            let target = a.id.clone();
            body = body.child(actions).when(a.denying, |d| {
                d.child(
                    row()
                        .gap(px(6.))
                        .child(self.field(reason_key(salty)))
                        .child(button(cx, "Deny", move |s| s.decide(salty, target.clone(), false, None))),
                )
            });
        }
        body.when(pending.len() > 1, |d| {
            d.child(scroll(if salty { "salty-later" } else { "later" }).flex_initial().max_h(px(72.)).children(
                pending[1..].iter().map(|p| {
                    row().gap(px(6.)).child(icon("hand")).child(label(title(p), 13., SOFT)).child(
                        label(text(&p[if p["kind"] == "edit" { "path" } else { "command" }]).to_owned(), 13., SOFT)
                            .truncate()
                            .flex_1(),
                    )
                }),
            ))
        })
    }
    pub fn conversation(&self, salty: bool, window: &Window, cx: &Cx) -> Div {
        let height = f32::from(window.viewport_size().height);
        let inset = if salty { 20. } else { 28. };
        let s = &self.s;
        let c = s.conv(salty);
        let key = "message";
        // found by reading the whole conversation
        let read = self.streams[usize::from(salty)]
            .read
            .get("", self.changes, || Read { waits: !held(&c.turns).is_empty(), usage: s.context_usage(salty) });
        let pending = if read.waits { held(&c.turns) } else { vec![] };
        let empty = c.turns.is_empty();
        let handle = &self.transcripts[usize::from(salty)];
        let width = if salty { panels::panel_width(compact_panel(s, window)) } else { workspace_width(s, window) };
        self.streams[usize::from(salty)].follow(handle, size(px(width), px(height)), c.streaming);
        // Clicking the chat surface puts the cursor in the composer, unless the
        // press lands on a button, a link or a drag that selects text. Buttons
        // stop the press bubbling here; a press that moves is a selection, so
        // only a press released where it landed counts. `s.focus` is drained by
        // `apply`, which focuses the input itself.
        let mut messages = scroll(if salty { "salty-turns" } else { "turns" })
            .track_scroll(handle)
            .w_full()
            .items_center()
            .px(px(inset))
            .py(px(12.))
            .when(salty, |d| d.pt(px(20.)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |ui, e: &MouseDownEvent, _, _| {
                    ui.chat_press[usize::from(salty)] = Some(e.position);
                }),
            )
            .on_mouse_up(MouseButton::Left, {
                let key: &'static str = if salty { "salty" } else { "message" };
                cx.listener(move |ui, e: &MouseUpEvent, w, cx| {
                    if ui.chat_press[usize::from(salty)]
                        .take()
                        .is_some_and(|p| (e.position - p).magnitude() <= f64::from(px(4.)))
                    {
                        ui.s.focus = Some(key);
                        ui.sync(w, cx);
                    }
                })
            });
        if empty {
            messages = messages
                .when(salty, |d| d.justify_center().child(self.salty_greeting(cx)))
                .when(!salty && c.folder.is_null(), |d| d.pt(px(height * 0.14 + 12.)))
                .when(!salty && !c.folder.is_null(), |d| d.justify_center())
                .when(!salty, |d| d.child(self.empty_chat(cx)));
        } else {
            let column = (width - 2. * inset).clamp(1., 704.);
            messages = messages.pb(self.stage.below(window)).child(
                col()
                    // The scroll range comes from the first layout pass. Wrap text at
                    // its final column width there, before measuring the stack height.
                    .w(px(column))
                    .flex_none()
                    .measure(if salty { "salty-stack" } else { "chat-stack" }, cx)
                    .child(self.transcript(salty, column, cx).gap(if salty { 16. } else { 15. })),
            );
        }
        let ready = !c.streaming && (!s.field("salty").trim().is_empty() || !c.files.is_empty()) && pending.is_empty();
        let docked = !pending.is_empty() || !salty && c.folder.is_null() && !empty;
        let composer = col()
            .flex_none()
            .w_full()
            .max_w(px(760.))
            .px(px(if salty { 12. } else { 28. }))
            .pb(px(if salty { 12. } else { 22. }))
            .gap(px(8.))
            .when(!pending.is_empty(), |d| d.child(self.approval(&pending, salty, cx)))
            .when_some(c.queued.as_ref(), |d, q| {
                let title = control("undo", format!("Queued · {}", text(&q["text"])));
                d.child(self.stage.beside_him(salty, action(cx, "restore", title, move |s| s.restore_queue(salty))))
            })
            .when(salty, |d| {
                d.child(
                    col()
                        .bg(rgb(CARD))
                        .rounded(px(12.))
                        .px(px(8.))
                        .pl(px(14.))
                        .py(px(8.))
                        .measure("salty-composer", cx)
                        .when(!c.files.is_empty(), |d| d.child(attachments::draft(&c.files, true, cx)))
                        .child(
                            row()
                                .gap(px(8.))
                                .items_end()
                                .child(
                                    div()
                                        .measure("salty-input", cx)
                                        .min_w_0()
                                        .flex_1()
                                        .py(px(4.))
                                        .child(self.inputs["salty"].clone()),
                                )
                                .child(composer_submit(cx, true, ready, c.streaming)),
                        ),
                )
            })
            .when(!salty, |d| {
                let blocked = c.folder.is_null() || !pending.is_empty();
                let ready = !blocked
                    && c.reading_files == 0
                    && (!s.chat_model().is_empty() || s.model_coming())
                    && (!s.field(key).trim().is_empty() || !c.files.is_empty());
                let auto = s.field("mode") == "auto";
                // beside a panel in a small window the controls take a second line
                let controls = row()
                    .gap(px(2.))
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .child(self.composer_menu("plus", composer_trigger("plus", ""), cx))
                    .when(empty && !c.streaming && !c.folder.is_null(), |d| {
                        d.child(self.composer_menu(
                            "project-menu",
                            composer_trigger("folder", text(&c.folder["name"])),
                            cx,
                        ))
                    })
                    .child(self.composer_menu(
                        "mode",
                        composer_trigger(
                            if auto { "bolt" } else { "hand" },
                            if auto { "Auto" } else { "Ask for edits" },
                        ),
                        cx,
                    ))
                    .map(|d| {
                        use basalt_desktop::composer::Thinking;
                        match s.thinking() {
                            Thinking::Hidden => d,
                            Thinking::Switch { on } => d.child(self.thinking_toggle(on, cx)),
                            Thinking::Efforts { selected, .. } => {
                                let (name, _) = effort_copy(selected);
                                d.child(self.composer_menu("think", composer_trigger("bulb", &name), cx))
                            }
                        }
                    });
                d.when(c.folder.is_null() && !empty, |d| d.child(self.recent_folders(cx))).child(
                    col()
                        .rounded(px(14.))
                        .bg(rgb(CARD))
                        .pt(px(12.))
                        .pl(px(16.))
                        .pr(px(10.))
                        .pb(px(8.))
                        .measure("chat-composer", cx)
                        .when(!c.streaming && read.usage.is_some_and(|u| u.nearly_full()), |d| {
                            d.child(label(
                                "Little room left for a reply. Start a new chat or raise the model’s context.",
                                13.,
                                0xd9a35a,
                            ))
                        })
                        .when(c.reading_files > 0, |d| {
                            d.child(label(format!("Reading {} remaining…", c.reading_files), 13., SOFT))
                        })
                        .when(!c.files.is_empty(), |d| d.child(attachments::draft(&c.files, false, cx)))
                        .child(
                            col()
                                .px(px(2.))
                                .py(px(2.))
                                .min_h(px(46.))
                                .max_h(px(206.5))
                                .measure("chat-input", cx)
                                .when(blocked, |d| {
                                    d.child(label(
                                        if s.field(key).is_empty() { s.message_hint() } else { s.field(key).into() },
                                        15.,
                                        0x74777e,
                                    ))
                                })
                                .when(!blocked, |d| d.child(self.inputs[key].clone())),
                        )
                        .child(
                            row()
                                .mt(px(4.))
                                .gap(px(8.))
                                .child(controls)
                                .when_some(read.usage, |d, usage| d.child(context_ring(usage, false)))
                                .child(composer_submit(cx, false, ready, c.streaming)),
                        ),
                )
            });
        let body = col();
        #[cfg(debug_assertions)]
        let body = if let Some(observer) = cx.try_global::<LayoutObserver>().filter(|_| salty) {
            let report = observer.0;
            body.on_children_prepainted(move |bounds, _, _| report("salty-turns", bounds[0]))
        } else {
            body
        };
        body.min_h_0()
            .flex_1()
            .min_w_0()
            .when(!salty, |d| d.h_full())
            .items_center()
            .child(messages)
            .child(self.stage.field(salty, width, docked, composer))
            .when(!salty, |d| {
                // GPUI finds nothing under the pointer after a key press until the mouse moves, and a file dragged in
                // from another app does not count as a move: without one of our own the drop would be lost.
                d.on_drag_move::<ExternalPaths>(|drag, w, cx| {
                    if w.last_input_was_keyboard() {
                        let moved = PlatformInput::MouseMove(drag.event.clone());
                        w.defer(cx, |w, cx| {
                            w.dispatch_event(moved, cx);
                        })
                    }
                })
                .on_drop(cx.listener(|ui, paths: &ExternalPaths, w, cx| {
                    if ui.s.modal.is_some() {
                        return;
                    }
                    let files =
                        paths.paths().iter().filter_map(|path| path.to_str().map(str::to_owned)).collect::<Vec<_>>();
                    if files.len() != paths.paths().len() {
                        ui.s.error = "The file path is not valid UTF-8.".into();
                    }
                    ui.s.attach_many(files);
                    ui.sync(w, cx)
                }))
            })
    }
    /// Thinking on or off, for a model without levels. Both faces are as wide, so nothing beside it moves.
    fn thinking_toggle(&self, on: bool, cx: &Cx) -> Stateful<Div> {
        let (symbol, ink, next, tip) = if on {
            ("bulb", SOFT, "off", "Turn thinking off")
        } else {
            ("bulb-off", 0x74777e, "on", "Turn thinking on")
        };
        let keyboard = self.sidebar_keys.keyboard;
        let button = action(cx, "think", composer_button(symbol, "Thinking", ink), move |s| {
            s.choose_composer("think", next);
            if keyboard {
                // the button keeps the focus, to be pressed again
                s.focus = None;
            }
        });
        sidebar::tab_stop(button, keyboard)
            .role(accesskit::Role::Button)
            .aria_label("Thinking")
            .aria_toggled(on.into())
            .debug_selector(|| "thinking-toggle".into())
            .tooltip(move |_, cx| cx.new(|_| Tip(tip.into())).into())
    }
    fn composer_menu(&self, mode: &'static str, trigger: Div, cx: &Cx) -> Div {
        let open = self.s.modal.as_deref() == Some(mode);
        div()
            .relative()
            .child(overlays::menu_trigger(
                cx,
                mode,
                trigger.debug_selector(move || format!("menu-{mode}")),
                open,
                move |s| s.modal = Some(mode.to_owned()),
            ))
            .when(open, |d| {
                let content = self.composer_options(mode, cx);
                d.child(deferred(
                    div()
                        .absolute()
                        .bottom(px(40.))
                        .left_0()
                        .w(px(if mode == "plus" { self.plus_menu_width(cx) } else { 300. }))
                        .child(overlays::popover(content, cx).w_full().measure("composer-menu", cx)),
                ))
            })
    }
    fn composer_options(&self, mode: &str, cx: &Cx) -> Div {
        let s = &self.s;
        if mode == "plus" {
            let models = self.menu_models();
            let mut d = col().gap(px(2.));
            if models.len() > 1 {
                let room = self.plus_menu_width(cx) - PLUS_ROW_CHROME;
                let names = models.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
                d = d.child(scroll("chat-models").flex_initial().max_h(px(270.)).gap(px(2.)).children(
                    models.into_iter().enumerate().map(|(i, m)| {
                        let key = format!("pick-model-{i}");
                        let mark =
                            if s.chat_model() == m.id { icon("check").text_color(rgb(ACCENT)) } else { icon("cube") };
                        let cut = text_width(cx, &m.name, 14.) > room;
                        let full = SharedString::from(m.name.clone());
                        let name = div()
                            .id(SharedString::from(format!("{key}-name")))
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .child(ellipsized_apart(m.name, names.clone(), "Geist", 14., FG))
                            .when(cut, |d| d.tooltip(move |_, cx| cx.new(|_| Tip(full.clone())).into()))
                            .measure(format!("{key}-name"), cx);
                        let color = engine_view::status_color(m.status);
                        let hex = div()
                            .id(SharedString::from(format!("{key}-state")))
                            .flex()
                            .flex_none()
                            .size(px(17.))
                            .items_center()
                            .justify_center()
                            .child(if m.status == "Loading" {
                                steps::pulsing_hexagon(color, 10., 11.)
                            } else {
                                steps::status_hexagon(color).into_any_element()
                            })
                            .tooltip(move |_, cx| cx.new(|_| Tip(m.status.into())).into())
                            .measure(format!("{key}-state"), cx);
                        let id = m.id;
                        let face = plus_row(cx, &key, mark, name).child(hex);
                        action(cx, ("pick-model", i), face, move |s| s.pick_model(&id))
                    }),
                ));
                // the same rule as the sidebar menu's, between the models and the actions
                d = d.child(div().h(px(1.)).my(px(4.)).mx(px(2.)).bg(rgb(HOVER)).flex_none());
            }
            let text =
                |key: &str, title: &'static str| label(title, 14., FG).truncate().measure(format!("{key}-name"), cx);
            return d
                .child(action(
                    cx,
                    "attach",
                    plus_row(cx, "attach", icon("clip"), text("attach", "Attach files")),
                    |s| s.picker("attach"),
                ))
                .child(action(
                    cx,
                    "agent-settings",
                    plus_row(cx, "agent-settings", icon("sliders"), text("agent-settings", "Agent settings")),
                    State::agent_settings,
                ));
        }
        if mode == "project-menu" {
            return self.projects_menu(cx);
        }
        if mode == "think" {
            let basalt_desktop::composer::Thinking::Efforts { efforts, selected, default } = s.thinking() else {
                return col();
            };
            return col().gap(px(2.)).children(efforts.into_iter().enumerate().map(|(i, id)| {
                let choice = id.to_owned();
                let (mut name, description) = effort_copy(id);
                if id == default {
                    name.push_str(" (default)");
                }
                let face = overlays::menu_option("bulb", name, description, id == selected);
                action(cx, ("think-choice", i), face, move |s| s.choose_composer("think", &choice))
                    .debug_selector(move || format!("think-choice-{i}"))
            }));
        }
        let key = "mode";
        let current = if s.field("mode") == "auto" { "auto" } else { "ask" };
        let opts = vec![
            ("ask", "Ask for edits", "Edits and commands wait for your OK"),
            ("auto", "Auto", "Edits and commands run, and git keeps every change"),
        ];
        col().gap(px(2.)).children(opts.into_iter().map(|(value, title, hint)| {
            action(
                cx,
                value,
                overlays::menu_option(
                    match value {
                        "auto" => "bolt",
                        "ask" => "hand",
                        _ => "bulb",
                    },
                    title,
                    hint,
                    value == current,
                ),
                move |s| s.choose_composer(key, value),
            )
        }))
    }
}
/// The "+" menu's row: one 17px icon column, the name, then whatever ends the row.
fn plus_row(cx: &Cx, key: &str, mark: Svg, name: impl IntoElement) -> Div {
    let mark = div().flex().flex_none().size(px(17.)).items_center().justify_center().child(mark);
    row()
        .gap(px(9.))
        .px(px(9.))
        .h(px(32.))
        .rounded(px(7.))
        .hover(|d| d.bg(rgb(HOVER)))
        .child(mark.measure(format!("{key}-icon"), cx))
        .child(name)
}
/// The "+" menu's narrowest width, and the widest it grows to for long model names.
const PLUS_MENU: (f32, f32) = (270., 340.);
/// Everything in the "+" menu's width but a model's name: popover and row insets, icon, gaps, the state's column.
const PLUS_ROW_CHROME: f32 = 6. * 2. + 9. * 2. + 17. + 9. + 9. + 17.;
fn text_width(cx: &Cx, value: &str, size: f32) -> f32 {
    let system = cx.text_system();
    let id = system.resolve_font(&font("Geist"));
    value.chars().filter_map(|c| system.advance(id, px(size), c).ok()).map(|a| f32::from(a.width)).sum()
}
pub(super) struct MenuModel {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) status: &'static str,
}
impl Desktop {
    /// The models the "+" menu offers, by display name; a name two models share shows their ids instead.
    pub(super) fn menu_models(&self) -> Vec<MenuModel> {
        let s = &self.s;
        let models = list(&s.frame["models"]).iter().filter(|m| !text(&m["id"]).is_empty()).collect::<Vec<_>>();
        let names = models.iter().map(|m| engine_view::display_name(s, text(&m["id"]), "")).collect::<Vec<_>>();
        models
            .iter()
            .zip(&names)
            .map(|(m, name)| {
                let id = text(&m["id"]).to_owned();
                let shared = names.iter().filter(|n| *n == name).count() > 1;
                MenuModel {
                    name: if shared { id.clone() } else { name.clone() },
                    id,
                    status: engine_view::model_status(m),
                }
            })
            .collect()
    }
    fn plus_menu_width(&self, cx: &Cx) -> f32 {
        let models = self.menu_models();
        if models.len() < 2 {
            return PLUS_MENU.0;
        }
        let widest = models.iter().map(|m| text_width(cx, &m.name, 14.)).fold(0., f32::max);
        (widest.ceil() + 1. + PLUS_ROW_CHROME).clamp(PLUS_MENU.0, PLUS_MENU.1)
    }
}
impl Desktop {
    pub fn switcher_view(&self, cx: &Cx) -> (String, Div) {
        let search = &self.s.search;
        let rows = std::iter::once(None).chain(search.hits.iter().map(Some)).enumerate().map(|(i, hit)| {
            let (title, snippet, folder) = hit
                .map(|v| (text(&v["title"]), text(&v["snippet"]), text(&v["folder"]["name"])))
                .unwrap_or(("New chat", "", ""));
            let body = col()
                .min_w_0()
                .flex_1()
                .child(label(title.to_owned(), 14., FG).truncate())
                .when(!snippet.is_empty(), |d| d.child(label(snippet.to_owned(), 13., SOFT).truncate()));
            let d = row()
                .rounded_md()
                .p(px(10.))
                .flex_none()
                .gap(px(10.))
                .hover(|d| d.bg(rgb(HOVER)))
                .when(i == search.selected, |d| d.bg(rgb(HOVER)))
                .child(body)
                .child(label(folder.to_owned(), 13., SOFT));
            action(cx, ("result", i), d, move |s| s.open_result(i))
        });
        (
            "Search chats".into(),
            col()
                .gap(px(8.))
                .child(self.field("query"))
                .child(scroll("results").h(px(310.)).flex_initial().children(rows)),
        )
    }
}

impl Desktop {
    fn salty_greeting(&self, cx: &Cx) -> Div {
        let s = &self.s;
        let mut body = col()
            .w_full()
            .flex_none()
            .measure("salty-greeting", cx)
            .items_center()
            .child(div().mb(px(6.75)).flex_none().child(self.stage.slot()));
        if s.model().is_empty() {
            if s.config["text"].is_string() && !s.configured() {
                return body.child(label("Salty needs a model. The server needs a model before it can start. Add one on the Models page.", 14., SOFT).text_center().line_height(px(21.7)).mb(px(16.))).child(button(
                    cx,
                    "Open Models",
                    |s| s.go(Page::Models),
                ));
            }
            body = body.child(
                label(format!("Salty needs a model running on {}.", s.name()), 14., SOFT)
                    .text_center()
                    .line_height(px(21.7))
                    .mb(px(16.)),
            );
            if s.configured()
                && s.engine["active"].is_string()
                && !matches!(text(&s.server["state"]), "running" | "starting")
                && s.data("engine-busy") != true
            {
                body = body.child(button(cx, "Start the engine", State::start_engine));
            }
            return body;
        }
        body.child(head("Ask me about Basalt.").text_color(rgb(0xe9eaec)).mt(px(8.)).mb(px(6.)).line_height(px(23.75)))
            .child(
                label(
                    format!(
                        "I read the live state of {} and Basalt's docs, and suggest config changes for you to save.",
                        s.name()
                    ),
                    14.,
                    SOFT,
                )
                .line_height(px(21.7))
                .text_center()
                .mb(px(16.)),
            )
            .children(s.greeting.questions().into_iter().enumerate().map(|(i, q)| {
                let q = q.to_owned();
                action(
                    cx,
                    ("salty-suggestion", i),
                    label(q.clone(), 14., 0xe9eaec)
                        .measure(if i == 0 { "salty-first" } else { "salty-second" }, cx)
                        .w_full()
                        .line_height(px(21.7))
                        .px(px(14.))
                        .py(px(10.))
                        .mb(px(8.))
                        .rounded(px(8.))
                        .bg(rgb(CARD))
                        .hover(|d| d.bg(rgb(0x1e1f23))),
                    move |s| s.ask_salty(&q),
                )
            }))
            .when_some(s.greeting.error.as_deref(), |d, e| {
                d.child(label(e.to_owned(), 13., SOFT)).child(button(cx, "Retry", State::greet_salty))
            })
    }
}

struct ContextTip(basalt_desktop::context_usage::Usage);
impl Render for ContextTip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        col()
            .w(px(285.))
            .gap(px(5.))
            .rounded_md()
            .p(px(12.))
            .bg(rgb(CARD))
            .border_1()
            .border_color(rgb(LINE))
            .child(label(self.0.description(), 14., FG))
            .child(label(self.0.detail(), 13., SOFT))
    }
}
fn context_ring(usage: basalt_desktop::context_usage::Usage, salty: bool) -> impl IntoElement {
    let fraction = usage.fraction();
    let color = if fraction > 0.8 { 0xd9a35a } else { SOFT };
    let ring = canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let arc = |portion: f64| {
                (0..=48)
                    .map(|i| {
                        let angle = std::f64::consts::TAU * portion * i as f64 / 48.;
                        bounds.center() + point(px(6. * angle.sin() as f32), px(-6. * angle.cos() as f32))
                    })
                    .collect::<Vec<_>>()
            };
            steps::stroke(window, &arc(1.), 1.6, rgb(0x3a3d42), true);
            if fraction > 0. {
                steps::stroke(window, &arc(fraction), 1.6, rgb(color), false)
            }
        },
    )
    .size(px(16.))
    .flex_none();
    row()
        .id(if salty { "salty-context" } else { "chat-context" })
        .gap(px(4.))
        .mr(px(8.))
        .child(ring)
        .child(label(format!("{:.0}%", (fraction * 100.).round()), 12., color))
        .tooltip(move |_, cx| cx.new(|_| ContextTip(usage)).into())
}

#[cfg(test)]
mod greeting_tests {
    use super::super::{Page, Panel, default_window_size, json, window_tests::window};
    use gpui::{TestAppContext, px, size};

    #[gpui::test]
    fn immediate_open_and_delayed_questions_keep_the_same_layout(cx: &mut TestAppContext) {
        assert_eq!(default_window_size(), size(px(1280.), px(800.)));
        for dimensions in [default_window_size(), size(px(960.), px(640.))] {
            let (view, win) = window(cx, Page::Chat);
            win.simulate_resize(dimensions);
            win.update(|w, app| {
                view.update(app, |ui, cx| {
                    ui.s.machine = json!({"id":"demo","name":"Studio"});
                    ui.s.server = json!({"state":"running"});
                    ui.s.receive(
                        json!({"event":"stream:message","data":{"type":"state","data":{"engine":{"model":"demo"}}}}),
                    );
                    ui.s.show_panel(Panel::Salty);
                    assert_eq!(ui.s.outbox.iter().filter(|p| p["args"][1] == "/a/v1/salty/suggest").count(), 1);
                    ui.sync(w, cx);
                })
            });
            win.run_until_parked();
            let items = ["salty-greeting", "salty-first", "salty-second", "salty-composer"];
            let before = items.map(|key| win.debug_bounds(key).unwrap());
            assert!(before[2].bottom() < before[3].top());
            win.update(|w,app|view.update(app,|ui,cx| {
                let id = ui.s.outbox.iter().find(|p|p["args"][1]=="/a/v1/salty/suggest").unwrap()["id"].clone();
                ui.s.receive(json!({"id":id,"reply":{"ok":true,"value":{"suggestions":["This delayed question is long enough to wrap onto a second line","Next"]}}}));
                ui.sync(w,cx);
            }));
            win.run_until_parked();
            assert_eq!(before, items.map(|key| win.debug_bounds(key).unwrap()));
            win.simulate_click(before[1].center(), Default::default());
            win.run_until_parked();
            win.update(|_, app| {
                let s = &view.read(app).s;
                assert_eq!(s.salty.queued.as_ref().unwrap()["text"], "How is my server doing?");
            });
        }
    }
}

#[cfg(test)]
mod effort_tests {
    use super::effort_copy;

    #[test]
    fn thinking_levels_have_distinct_display_copy() {
        let mut descriptions = std::collections::HashSet::new();
        for (id, name) in [
            ("max", "Maximum"),
            ("xhigh", "Extra high"),
            ("high", "High"),
            ("medium", "Medium"),
            ("low", "Low"),
            ("minimal", "Minimal"),
            ("none", "Off"),
            ("deep_search", "Deep search"),
        ] {
            let (title, hint) = effort_copy(id);
            assert_eq!(title, name);
            assert!(!hint.is_empty() && descriptions.insert(hint));
        }
    }
}
