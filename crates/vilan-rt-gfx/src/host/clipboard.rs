//! The native program's side of the system clipboard's text (F173): the
//! three externs, over the host proper's [`crate::host_proper::clipboard`]
//! (where the worker, its order and its end are documented). A read answers
//! through a promise, resolved in a later turn by an I/O source the
//! clipboard's thread wakes the executor's loop for.

pub use crate::host_proper::clipboard::use_memory;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc;

use vilan_rt::executor::{Interest, IoSource, Task, loop_waker, promise, register_io};
use vilan_rt::{Str, str_new};

use crate::host_proper::clipboard::read;

/// `__gfx_clipboard_text()` — `std::gfx::clipboard_text`: the clipboard's
/// text, or `None` (no text, no clipboard, or no answer from its owner in
/// `arboard`'s four seconds). Async: the answer reaches the program in a
/// later turn, and the window never waits for it.
pub fn text() -> Task<Option<Str>> {
    promise(Rc::new(|resolve: Rc<dyn Fn(Option<Str>)>| {
        let (sender, received) = mpsc::channel();
        register_io(Rc::new(ReadAnswer {
            received,
            resolve,
            done: Cell::new(false),
        }));
        let waker = loop_waker();
        read(move |text| {
            // The read's source is gone only when the program is.
            let _ = sender.send(text);
            waker.wake();
        });
    }))
}

/// `__gfx_set_clipboard_text(text)` — `std::gfx::set_clipboard_text`.
pub fn set_text(text: &Str) {
    crate::host_proper::clipboard::set_text(text);
}

/// One read's answer, on its way from the worker's thread: the source that
/// resolves the read's promise in a turn, live until it has.
struct ReadAnswer {
    received: mpsc::Receiver<Option<String>>,
    resolve: Rc<dyn Fn(Option<Str>)>,
    done: Cell<bool>,
}

impl IoSource for ReadAnswer {
    fn poll(&self) -> bool {
        if self.done.get() {
            return false;
        }
        match self.received.try_recv() {
            Ok(text) => {
                self.done.set(true);
                (self.resolve)(text.as_deref().map(str_new));
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            // The worker is gone without answering: no text.
            Err(mpsc::TryRecvError::Disconnected) => {
                self.done.set(true);
                (self.resolve)(None);
                true
            }
        }
    }

    /// Nothing to watch: the worker wakes the loop when the answer is in.
    fn interest(&self, _interest: &mut Interest) -> bool {
        true
    }

    fn is_live(&self) -> bool {
        !self.done.get()
    }
}

#[cfg(test)]
mod tests;
