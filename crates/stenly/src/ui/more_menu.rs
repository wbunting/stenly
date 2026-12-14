//! Row action menus on desktops without NSMenu. Opening a menu must never
//! implicitly run its first action (which may even be destructive).
use super::{MenuEntry, icon_button};
use crate::{icons, theme};
use gpui::{App, ElementId, IntoElement, Window, div, prelude::*, px};
use std::rc::Rc;

type Pick = Rc<dyn Fn(usize, &mut Window, &mut App)>;

#[derive(IntoElement)]
struct MoreButton {
    id: ElementId,
    entries: Vec<MenuEntry>,
    pick: Pick,
}

pub fn more_button(
    id: impl Into<ElementId>,
    entries: Vec<MenuEntry>,
    on_pick: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    MoreButton {
        id: id.into(),
        entries,
        pick: Rc::new(on_pick),
    }
}

impl RenderOnce for MoreButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let open = window.use_keyed_state(self.id.clone(), cx, |_, _| {
            None::<(gpui::Point<gpui::Pixels>, gpui::FocusHandle)>
        });
        // Focus can move directly to another overlay (e.g. Ctrl-F) without
        // an outside click. Check the previous frame's subtree on redraw;
        // the root itself may not have been painted yet on the opening frame.
        if let Some((_, focus)) = open.read(cx)
            && !focus.is_focused(window)
            && !focus.contains_focused(window, cx)
        {
            open.write(cx, None);
        }
        let state = open.read(cx).clone();
        let trigger = icon_button(self.id, icons::ELLIPSIS, 22., 12., "More")
            .focusable()
            .tab_stop(true)
            .focus_visible(|s| s.bg(theme::selected()))
            .aria_expanded(state.is_some())
            .on_click({
                let open = open.clone();
                move |event, window, cx| {
                    cx.stop_propagation();
                    let focus = cx.focus_handle();
                    window.focus(&focus, cx);
                    open.write(cx, Some((event.position(), focus)));
                }
            });
        let Some((position, focus)) = state else {
            return trigger;
        };

        // Keep arrow navigation inside this menu, not the window's tab order.
        let actions: Vec<_> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.enabled && !e.header && e.title != "-")
            .map(|(i, _)| {
                let handle =
                    window.use_keyed_state(("more-item", i), cx, |_, cx| cx.focus_handle());
                (i, handle.read(cx).clone())
            })
            .collect();
        let keys = actions.clone();
        let cancel = open.clone();
        let dismiss = open.clone();
        let mut menu = div()
            .id("more-menu")
            .debug_selector(|| "more-menu".into())
            .role(gpui::Role::Menu)
            .track_focus(&focus)
            .occlude()
            .w(px(190.))
            .flex()
            .flex_col()
            .p(px(4.))
            .rounded(px(9.))
            .border_1()
            .border_color(theme::divider())
            .bg(theme::palette_bg())
            .shadow_lg()
            .text_size(px(theme::BODY))
            .text_color(theme::text())
            .on_mouse_down_out(move |_, _, cx| {
                cancel.write(cx, None);
                cx.stop_propagation();
            })
            .on_key_down(move |event, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" | "tab" => dismiss.write(cx, None),
                    "up" | "down" if !keys.is_empty() => {
                        let current = keys
                            .iter()
                            .position(|(_, handle)| handle.is_focused(window));
                        let n = keys.len();
                        let next = if event.keystroke.key == "up" {
                            (current.unwrap_or(0) + n - 1) % n
                        } else {
                            current.map_or(0, |i| (i + 1) % n)
                        };
                        window.focus(&keys[next].1, cx);
                    }
                    _ => return,
                }
                cx.stop_propagation();
            });
        for (i, entry) in self.entries.into_iter().enumerate() {
            if entry.title == "-" {
                menu = menu.child(div().my(px(4.)).h(px(1.)).bg(theme::divider()));
                continue;
            }
            let pick = self.pick.clone();
            let open = open.clone();
            let item = div()
                .id(("action", i))
                .role(gpui::Role::MenuItem)
                .rounded(px(5.))
                .px(px(10.))
                .h(px(28.))
                .flex()
                .items_center()
                .child(entry.title);
            let item = if let Some((_, handle)) = actions.iter().find(|(index, _)| *index == i) {
                item.track_focus(handle)
                    .focus_visible(|s| s.bg(theme::selected()))
                    .hover(|s| s.bg(theme::selected()))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        open.write(cx, None);
                        pick(i, window, cx);
                    })
            } else {
                item.text_color(theme::muted())
            };
            menu = menu.child(item);
        }
        let popup = gpui::anchored()
            .anchor(gpui::Anchor::TopRight)
            .position(position)
            .child(menu);
        trigger.child(gpui::deferred(popup).with_priority(3))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Context, Modifiers, TestAppContext, point};

    #[derive(Default)]
    struct Row(Vec<usize>);

    impl Render for Row {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let row = cx.weak_entity();
            div().size_full().child(more_button(
                "test-more",
                vec![
                    MenuEntry::item("Copy Transcript"),
                    MenuEntry::separator(),
                    MenuEntry::item("Delete"),
                ],
                move |i, _, cx| {
                    let _ = row.update(cx, |r, _| r.0.push(i));
                },
            ))
        }
    }

    #[gpui::test]
    fn focus_transfer_dismisses_without_picking(cx: &mut TestAppContext) {
        let (row, cx) = cx.add_window_view(|_, _| Row::default());
        cx.run_until_parked();
        cx.simulate_click(point(px(10.), px(10.)), Modifiers::none());
        cx.run_until_parked();
        cx.simulate_keystrokes("down down");
        cx.run_until_parked();
        assert!(cx.debug_bounds("more-menu").is_some());
        let _other = cx.update(|window, cx| {
            let other = cx.focus_handle();
            window.focus(&other, cx);
            other
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("more-menu").is_none());
        row.read_with(cx, |row, _| assert!(row.0.is_empty()));
    }

    #[gpui::test]
    fn opens_without_acting_and_dispatches_only_the_selected_item(cx: &mut TestAppContext) {
        let (row, cx) = cx.add_window_view(|_, _| Row::default());
        cx.run_until_parked();
        let trigger = point(px(10.), px(10.));
        for expected in [None, Some(0), Some(2)] {
            cx.simulate_click(trigger, Modifiers::none());
            cx.run_until_parked();
            let bounds = cx.debug_bounds("more-menu").expect("menu opened");
            if let Some(i) = expected {
                let y = if i == 0 {
                    bounds.top() + px(16.)
                } else {
                    bounds.bottom() - px(16.)
                };
                cx.simulate_click(point(bounds.center().x, y), Modifiers::none());
            } else {
                cx.simulate_keystrokes("up escape");
            }
            cx.run_until_parked();
            assert!(
                cx.debug_bounds("more-menu").is_none(),
                "dismiss after {expected:?}"
            );
        }
        row.read_with(cx, |row, _| assert_eq!(row.0, [0, 2]));
    }
}
