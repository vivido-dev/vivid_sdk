//! Final GUI admission rechecks the producer's watchdog after native queueing.

// Rust guideline compliant 2026-10-07
use super::*;
use crate::gui::{
    AppContext as _, Context, EntityInputHandler, FocusHandle, IntoElement, ParentElement as _,
    Render, Styled as _, TestAppContext, canvas, div,
};
use std::{cell::RefCell, ops::Range, rc::Rc};
use vivid_protocol::{revision::SurfaceGeneration, time::Monotonic};

#[derive(Default)]
struct Reports {
    commits: Vec<String>,
    preedit: String,
    document: Option<HostedTextContext>,
}
struct Field {
    focus: FocusHandle,
    reports: Rc<RefCell<Reports>>,
}
impl Render for Field {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::gui::InteractiveElement as _;
        let focus = self.focus.clone();
        let view = cx.entity();
        div().size_full().track_focus(&self.focus).child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, cx| {
                    window.handle_input(&focus, gui::ElementInputHandler::new(bounds, view), cx)
                },
            )
            .size_full(),
        )
    }
}
impl EntityInputHandler for Field {
    fn hosted_text_context(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<HostedTextContext> {
        self.reports.borrow().document.clone()
    }
    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if let Some(document) = &mut self.reports.borrow_mut().document {
            let offset = document.offset_utf16 as usize;
            // This fixture uses ASCII for mutation; Unicode conversion is covered by GPUI.
            document.anchor = (range.start - offset) as u32;
            document.cursor = (range.end - offset) as u32;
        }
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gui::UTF16Selection> {
        Some(gui::UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.reports.borrow_mut().preedit.clear();
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.reports.borrow_mut().commits.push(text.into());
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.reports.borrow_mut().preedit = text.into();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: gui::Bounds<gui::Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<gui::Bounds<gui::Pixels>> {
        Some(bounds)
    }
    fn character_index_for_point(
        &mut self,
        _: gui::Point<gui::Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
fn input() -> Injection {
    let mut input = crate::gui_remote::Shared::new()
        .injection
        .into_inner()
        .unwrap();
    input.lifecycle = Some(Arc::new(crate::SessionLifecycle::new()));
    input.guard.set_preconditions(crate::DesktopPreconditions {
        surface_present: true,
        surface_generation: SurfaceGeneration::new(1),
        capability_mask: crate::INPUT_CLASS_KEYBOARD,
        presented: true,
        lane_live: true,
    });
    input
        .guard
        .enable(
            7,
            SurfaceGeneration::new(1),
            crate::INPUT_CLASS_KEYBOARD,
            2_000_000,
            0,
        )
        .unwrap();
    input
        .guard
        .handle_bound_at(
            &crate::InputBindingStatus {
                producer_epoch: 1,
                grant_generation: 1,
                context_id: 1,
                surface_id: 7,
                surface_generation: 1,
                effective_classes: crate::INPUT_CLASS_KEYBOARD,
                state: 1,
                reason: 0,
                watchdog_timeout_us: 2_000_000,
            },
            Monotonic::ZERO,
        )
        .unwrap();
    input
}
fn producer(input: &Injection) -> Producer {
    let state = Arc::new(State::default());
    state.bound.lock().unwrap().tag = input.guard.current_tag().map(binding);
    Producer {
        state,
        region: windows::Region::FULL,
        configured: true,
        accessible_tree: None,
        target: None,
        editor: 0,
        generation: 0,
        reset: 0,
        tag: None,
        marked: false,
        document: None,
        revision: 0,
    }
}
#[test]
fn stopping_one_keyboard_service_retires_its_repeat_policy_before_gui_dispatch() {
    let input = input();
    let tag = input.guard.current_tag().unwrap();
    let first = producer(&input);
    let peer = producer(&input);
    let fast = KeyRepeat::new(120, 80).unwrap();
    for service in [&first, &peer] {
        let mut bound = service.state.bound.lock().unwrap();
        bound.repeat = Some(fast);
        bound.keyboard.push_back(KeyboardContext {
            key: None,
            caps_lock: true,
        });
    }
    first.state.stop();
    assert!(first.mapping(tag).is_none());
    assert_eq!(first.lock_state(tag, None).unwrap(), (None, false));
    assert_eq!(peer.mapping(tag).unwrap().1, Some(fast));
    assert_eq!(peer.lock_state(tag, None).unwrap(), (Some(true), true));
}

#[test]
fn ordered_lock_changes_wait_for_physical_reports_and_do_not_cross_owners() {
    let input = input();
    let tag = input.guard.current_tag().unwrap();
    let first = producer(&input);
    let peer = producer(&input);
    let record = |key, caps_lock| KeyboardContext { key, caps_lock };
    first.state.bound.lock().unwrap().keyboard.extend([
        record(None, true),
        record(Some((4, true)), true),
        record(None, false),
        record(Some((4, false)), false),
    ]);
    peer.state
        .bound
        .lock()
        .unwrap()
        .keyboard
        .push_back(record(None, true));
    assert_eq!(first.lock_state(tag, None).unwrap(), (Some(true), true));
    assert_eq!(first.lock_state(tag, None).unwrap(), (None, true));
    assert_eq!(
        first.lock_state(tag, Some((4, true))).unwrap(),
        (Some(true), true)
    );
    assert_eq!(first.lock_state(tag, None).unwrap(), (Some(false), true));
    assert_eq!(
        first.lock_state(tag, Some((4, false))).unwrap(),
        (Some(false), true)
    );
    assert_eq!(
        first.lock_state(tag, Some((5, true))).unwrap(),
        (None, false)
    );
    assert_eq!(peer.lock_state(tag, None).unwrap(), (Some(true), true));
    first
        .state
        .bound
        .lock()
        .unwrap()
        .keyboard
        .push_back(record(Some((4, true)), true));
    assert!(first.lock_state(tag, Some((5, true))).is_err());
}

fn queue(producer: &Producer, edit: Edit, end: Instant) {
    producer.state.bound.lock().unwrap().jobs.push_back(Job {
        operation: Operation {
            editor: producer.editor,
            reset: producer.reset,
            edit,
        },
        end,
    });
}
#[test]
fn secondary_editor_reports_caret_in_canvas_coordinates() {
    use crate::gui::{Bounds, point, px, size};
    let mut cx = TestAppContext::single();
    let handle = cx.add_window(|window, cx| {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Field {
            focus,
            reports: Default::default(),
        }
    });
    let input = input();
    let mut producer = producer(&input);
    cx.update_window(handle.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
        let bounds = Bounds::new(point(px(20.), px(10.)), size(px(40.), px(20.)));
        producer.set_region(windows::Region::new(bounds, [80., 80.]), window);
        producer.pump(&input, window, cx).unwrap();
        let bound = producer.state.bound.lock().unwrap();
        let caret = bound.snapshot.as_ref().unwrap().0.caret.unwrap();
        assert_eq!(caret, [0.25, 0.125, 0.5, 0.25]);
    })
    .unwrap();
}

#[test]
fn queued_native_edits_recheck_revocation_and_expiry_without_cancelling_a_peer() {
    let mut cx = TestAppContext::single();
    let reports = [
        Rc::new(RefCell::new(Reports::default())),
        Rc::new(RefCell::new(Reports::default())),
    ];
    let windows = reports.each_ref().map(|reports| {
        cx.add_window(|window, cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            Field {
                focus,
                reports: reports.clone(),
            }
        })
    });
    let mut inputs = [input(), input()];
    assert_eq!(inputs[0].guard.current_tag(), inputs[1].guard.current_tag());
    let mut producers = [producer(&inputs[0]), producer(&inputs[1])];
    for i in 0..2 {
        cx.update_window(windows[i].into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            producers[i].pump(&inputs[i], window, cx).unwrap();
        })
        .unwrap();
    }
    for p in &producers {
        queue(
            p,
            Edit {
                preedit: "é😀漢".into(),
                selection: Some((2, 6)),
                ..Default::default()
            },
            Instant::now() + BUDGET,
        );
    }
    for i in 0..2 {
        cx.update_window(windows[i].into(), |_, window, cx| {
            producers[i].pump(&inputs[i], window, cx).unwrap()
        })
        .unwrap();
    }
    assert_eq!(reports[0].borrow().preedit, "é😀漢");
    assert_eq!(reports[1].borrow().preedit, "é😀漢");
    for p in &producers {
        queue(
            p,
            Edit {
                commit: Some("commit".into()),
                ..Default::default()
            },
            Instant::now() + BUDGET,
        );
    }
    inputs[0].revoke();
    for i in 0..2 {
        cx.update_window(windows[i].into(), |_, window, cx| {
            producers[i].pump(&inputs[i], window, cx).unwrap()
        })
        .unwrap();
    }
    assert!(reports[0].borrow().commits.is_empty());
    assert!(reports[0].borrow().preedit.is_empty());
    assert_eq!(reports[1].borrow().commits, ["commit"]);
    queue(
        &producers[1],
        Edit {
            commit: Some("expired".into()),
            ..Default::default()
        },
        Instant::now() - BUDGET,
    );
    cx.update_window(windows[1].into(), |_, window, cx| {
        producers[1].pump(&inputs[1], window, cx).unwrap()
    })
    .unwrap();
    assert_eq!(reports[1].borrow().commits, ["commit"]);
    queue(
        &producers[1],
        Edit {
            preedit: "pending".into(),
            ..Default::default()
        },
        Instant::now() + BUDGET,
    );
    inputs[1].origin = Instant::now() - Duration::from_secs(3);
    cx.update_window(windows[1].into(), |_, window, cx| {
        producers[1].pump(&inputs[1], window, cx).unwrap()
    })
    .unwrap();
    assert!(reports[1].borrow().preedit.is_empty());
}

#[test]
fn queued_absolute_edits_recheck_document_revision_and_sensitive_mode_per_owner() {
    let mut cx = TestAppContext::single();
    let reports = [0, 1].map(|_| {
        Rc::new(RefCell::new(Reports {
            document: Some(HostedTextContext {
                text: "abcd".into(),
                cursor: 4,
                anchor: 4,
                offset_utf16: 100,
                sensitive: false,
            }),
            ..Default::default()
        }))
    });
    let windows = reports.each_ref().map(|reports| {
        cx.add_window(|window, cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            Field {
                focus,
                reports: reports.clone(),
            }
        })
    });
    let inputs = [input(), input()];
    let mut producers = [producer(&inputs[0]), producer(&inputs[1])];
    for i in 0..2 {
        cx.update_window(windows[i].into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            producers[i].pump(&inputs[i], window, cx).unwrap();
        })
        .unwrap();
        queue(
            &producers[i],
            Edit {
                revision: Some(1),
                document_selection: Some((0, 2)),
                ..Default::default()
            },
            Instant::now() + BUDGET,
        );
        queue(
            &producers[i],
            Edit {
                revision: Some(1),
                replacement: Some((0, 4)),
                commit: Some("stale".into()),
                ..Default::default()
            },
            Instant::now() + BUDGET,
        );
        queue(
            &producers[i],
            Edit {
                revision: Some(1),
                commit: Some("relative".into()),
                ..Default::default()
            },
            Instant::now() + BUDGET,
        );
    }
    for i in 0..2 {
        cx.update_window(windows[i].into(), |_, window, cx| {
            producers[i].pump(&inputs[i], window, cx).unwrap()
        })
        .unwrap();
        assert_eq!(reports[i].borrow().commits, ["relative"]);
        assert_eq!(producers[i].revision, 2);
    }
    let old = producers[0].editor;
    reports[0].borrow_mut().document = Some(HostedTextContext {
        text: String::new(),
        cursor: 0,
        anchor: 0,
        offset_utf16: 0,
        sensitive: true,
    });
    for p in &producers {
        queue(
            p,
            Edit {
                commit: Some("late".into()),
                ..Default::default()
            },
            Instant::now() + BUDGET,
        );
    }
    for i in 0..2 {
        cx.update_window(windows[i].into(), |_, window, cx| {
            producers[i].pump(&inputs[i], window, cx).unwrap()
        })
        .unwrap();
    }
    assert!(
        producers[0].editor > old,
        "mode changes retire callbacks even without app notification"
    );
    assert_eq!(reports[0].borrow().commits, ["relative"]);
    assert_eq!(reports[1].borrow().commits, ["relative", "late"]);
    assert!(producers[0].snapshot().unwrap().text.is_empty());
}

#[test]
fn assistive_dispatch_rechecks_the_current_draw_grant_and_deadline() {
    use crate::gui::{
        AccessibleAction, InteractiveElement as _, Role, StatefulInteractiveElement as _,
    };
    struct Button {
        label: &'static str,
        calls: Rc<RefCell<Vec<AccessibleAction>>>,
    }
    impl Render for Button {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let mut button = div().id("button").role(Role::Button).aria_label(self.label);
            for action in [AccessibleAction::Click, AccessibleAction::Focus] {
                let calls = self.calls.clone();
                button =
                    button.on_a11y_action(action, move |_, _, _| calls.borrow_mut().push(action));
            }
            button
        }
    }
    let mut test = TestAppContext::single();
    let calls = Rc::new(RefCell::new(Vec::new()));
    let window = test.add_window(|_, _| Button {
        label: "Initial button",
        calls: calls.clone(),
    });
    let mut input = input(); // This grant admits keyboard focus only.
    let mut producer = producer(&input);
    producer.state.bound.lock().unwrap().request_tree = true;
    test.update_window(window.into(), |_, window, cx| {
        producer.pump(&input, window, cx).unwrap();
        window.draw(cx).clear(cx);
    })
    .unwrap();
    let queue = |producer: &Producer, action, lifetime| {
        let tree = producer
            .accessible_tree
            .as_ref()
            .unwrap()
            .borrow()
            .clone()
            .unwrap();
        let entries = serde_json::to_value(&*tree).unwrap();
        let node = entries["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["role"] == Role::Button as u8)
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        assert_eq!(
            tree.supports(node, action),
            matches!(action, TreeAction::Focus)
        );
        // Inject the suppressed Click as well to exercise final grant admission.
        producer
            .state
            .bound
            .lock()
            .unwrap()
            .assist
            .push_back(AssistJob {
                tree,
                request: AssistRequest {
                    node,
                    action,
                    deadline_ms: AssistRequest::now_ms().unwrap() + 1000,
                },
                end: Instant::now() + lifetime,
            });
    };
    queue(&producer, TreeAction::Focus, BUDGET);
    window
        .update(&mut test, |view, _, cx| {
            view.label = "Replacement button";
            cx.notify();
        })
        .unwrap();
    let pump = |test: &mut TestAppContext, producer: &mut Producer, input: &Injection| {
        test.update_window(window.into(), |_, window, cx| {
            producer.pump(input, window, cx).unwrap()
        })
        .unwrap();
    };
    pump(&mut test, &mut producer, &input);
    queue(&producer, TreeAction::Click, BUDGET);
    pump(&mut test, &mut producer, &input);
    queue(&producer, TreeAction::Focus, Duration::ZERO);
    pump(&mut test, &mut producer, &input);
    assert!(calls.borrow().is_empty());
    queue(&producer, TreeAction::Focus, BUDGET);
    pump(&mut test, &mut producer, &input);
    assert_eq!(&*calls.borrow(), &[AccessibleAction::Focus]);
    queue(&producer, TreeAction::Focus, BUDGET);
    input.revoke();
    pump(&mut test, &mut producer, &input);
    assert_eq!(&*calls.borrow(), &[AccessibleAction::Focus]);
}
