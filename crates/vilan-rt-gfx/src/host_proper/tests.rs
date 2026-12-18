//! The host proper without any runtime (gfx-dev-host.md S1): the contract
//! of the module documentation exercised with plain Rust closures, as a
//! second host supplies them. These run with the crate's default features
//! and without them (`--no-default-features`, where `vilan-rt` is not in the
//! tree at all). The native face over the same functions is pinned in
//! `crate::host`'s tests.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use super::*;

/// Every call of a plain closure, in order.
type Log = Rc<RefCell<Vec<String>>>;

/// Marks the window system started, without opening one: what [`start`]
/// records on a machine with a display.
fn pretend_started() {
    STATE.with(|state| state.borrow_mut().system = WindowSystem::Ready);
}

#[test]
fn an_open_before_the_window_system_started_is_refused_with_the_reason() {
    assert_eq!(
        open("t", 100.0, 100.0, 1.0, 1.0, 1.0, 1.0),
        Err(
            "cannot open a window: this program's `main` did not start the window system"
                .to_string()
        )
    );
    pretend_started();
    let refusal = open("t", 0.5, 100.0, 1.0, 1.0, 1.0, 1.0).expect_err("a side under 1 dp");
    assert!(refusal.contains("at least 1"), "{refusal}");
}

/// The contract's first and fourth items: the open's answer reaches the
/// closure `on_open` gave, from `window_work` in a turn, then the window's
/// events reach its event callback, one kind of work per call.
#[test]
fn a_windows_work_answers_its_open_through_a_plain_closure_then_hands_over_its_events() {
    pretend_started();
    let id = open("plain", 320.0, 200.0, 1.0, 1.0, 1.0, 1.0).expect("asked for");
    assert!(window_live(id));
    let log: Log = Rc::default();
    let answered = Rc::clone(&log);
    on_open(
        id,
        Rc::new(move |answer| answered.borrow_mut().push(format!("answer {answer:?}"))),
    );
    let listened = Rc::clone(&log);
    on_event(
        id,
        Rc::new(move || {
            while event_next(id) >= 0 {
                listened
                    .borrow_mut()
                    .push(format!("event {} {}", event_number(0), event_text()));
            }
        }),
    );
    assert!(!window_work(id), "nothing until the host has an answer");
    // What the shell's settle leaves once it made the window.
    with_window(id, |slot| {
        slot.answer = Some(Ok(id));
        input::enqueue(&mut slot.events, RawEvent::text_input("é".to_string()));
    });
    assert!(window_work(id), "the answer first");
    assert!(window_work(id), "then the events");
    assert!(!window_work(id), "then nothing: no window exists to draw");
    assert_eq!(
        *log.borrow(),
        [format!("answer Ok({id})"), "event 0 é".to_string()]
    );
}

#[test]
fn a_window_that_could_not_be_made_answers_why_and_is_gone() {
    pretend_started();
    let id = open("doomed", 320.0, 200.0, 1.0, 1.0, 1.0, 1.0).expect("asked for");
    let answer: Rc<RefCell<Option<Result<u32, String>>>> = Rc::default();
    let kept = Rc::clone(&answer);
    on_open(id, Rc::new(move |given| *kept.borrow_mut() = Some(given)));
    with_window(id, |slot| slot.answer = Some(Err("no adapter".to_string())));
    assert!(window_work(id));
    assert_eq!(*answer.borrow(), Some(Err("no adapter".to_string())));
    assert!(!window_live(id));
}

/// An alarm a second host would supply: it records what was armed and fires
/// or cancels only when the test says.
#[derive(Default)]
struct ManualAlarms {
    log: Log,
    armed: RefCell<Vec<Box<dyn FnOnce()>>>,
}

impl Alarms for Rc<ManualAlarms> {
    fn arm(&self, milliseconds: i32, fire: Box<dyn FnOnce()>) -> Box<dyn FnOnce()> {
        self.log.borrow_mut().push(format!("arm {milliseconds}"));
        self.armed.borrow_mut().push(fire);
        let log = Rc::clone(&self.log);
        Box::new(move || log.borrow_mut().push("cancel".to_string()))
    }
}

/// The contract's third item: element timers wait on the host's alarm, one
/// at a time for the earliest due time, and its firing runs what is due.
#[test]
fn element_timers_wait_on_the_hosts_alarm() {
    let alarms = Rc::new(ManualAlarms::default());
    set_alarms(Rc::new(Rc::clone(&alarms)));
    let element = ui::node(0);
    let fired: Log = Rc::default();
    let heard = Rc::clone(&fired);
    let later = ui::timer(&element, 60_000.0, -1.0, Rc::new(|| {}));
    ui::timer(
        &element,
        0.0,
        -1.0,
        Rc::new(move || heard.borrow_mut().push("due".to_string())),
    );
    assert_eq!(ui::timer_count(), 2);
    let fire = alarms
        .armed
        .borrow_mut()
        .pop()
        .expect("the earliest is armed");
    fire();
    assert_eq!(*fired.borrow(), ["due"]);
    assert_eq!(ui::timer_count(), 1, "the minute's timer still waits");
    ui::cancel_timer(later);
    assert_eq!(ui::timer_count(), 0);
    let log = alarms.log.borrow();
    assert_eq!(log[0], "arm 60000", "the first timer armed for its minute");
    assert_eq!(log[1], "arm 0", "the earlier one re-armed the alarm");
    assert_eq!(log[2], "cancel", "and cancelled the minute's");
    assert_eq!(log.last().map(String::as_str), Some("cancel"));
}

#[test]
fn a_timer_set_before_the_host_gave_its_alarm_fails_the_program() {
    let element = ui::node(0);
    let failure = std::panic::catch_unwind(|| ui::timer(&element, 10.0, -1.0, Rc::new(|| {})))
        .expect_err("no alarm");
    let message = failure.downcast_ref::<String>().expect("a String payload");
    assert!(message.contains("set_alarms"), "{message}");
}

/// The contract's failure: a call the program got wrong panics with the
/// reason as a `String`, what the native runtime's guard prints.
#[test]
fn a_wrong_call_fails_with_a_string_payload() {
    let alive = ui::element_count();
    let failure = std::panic::catch_unwind(|| ui::node(99)).expect_err("no such kind");
    assert_eq!(
        failure.downcast_ref::<String>().map(String::as_str),
        Some("99 is not a `std::ui` element kind code")
    );
    assert_eq!(ui::element_count(), alive, "nothing was made");
}

/// A clipboard read's answer arrives on the clipboard's thread, for the host
/// to carry to its loop.
#[test]
fn a_clipboard_read_answers_on_the_clipboards_thread() {
    clipboard::use_memory();
    clipboard::set_text("copied");
    let (sender, received) = mpsc::channel();
    clipboard::read(move |text| {
        let thread = std::thread::current().name().map(str::to_string);
        sender.send((text, thread)).expect("the test waits");
    });
    let (text, thread) = received.recv().expect("every read is answered");
    assert_eq!(text.as_deref(), Some("copied"));
    assert_eq!(thread.as_deref(), Some("vilan clipboard"));
    clipboard::shut_down();
}

/// With no clipboard to reach (no display), a read still answers: `None`.
#[test]
fn with_no_clipboard_to_reach_a_read_answers_none() {
    clipboard::use_for_tests(Box::new(|| Err("no display".to_string())));
    let (sender, received) = mpsc::channel();
    clipboard::read(move |text| sender.send(text).expect("the test waits"));
    assert_eq!(received.recv().expect("answered"), None);
    clipboard::shut_down();
}

#[test]
fn a_frame_is_drawn_at_the_text_scale_and_the_host_clock_moves_forward() {
    assert_eq!(TEXT_SCALE, 1.0);
    let first = input::host_clock();
    assert!(input::host_clock() >= first);
    assert!(input::since_start() >= first.as_secs_f64() * 1000.0);
}
