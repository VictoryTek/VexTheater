//! Helpers shared by the unit tests.

use std::future::Future;

/// Runs `future` on a main context of its own, so tests can run in parallel.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let context = glib::MainContext::new();
    // Never freed: whoever releases a context's last reference destroys what is still
    // pending on it, and GLib's worker thread can be the one. It takes a reference for
    // each `GTask`, and may still hold it after the test thread has seen the task
    // complete. Destroying a pending local task there aborts the whole test binary.
    std::mem::forget(context.clone());
    context
        .with_thread_default(|| context.block_on(future))
        .unwrap()
}

// Stands in for GLib's worker thread releasing the last reference it holds, which in
// real tests only happens when it loses a narrow race.
#[test]
fn a_context_released_by_another_thread_keeps_its_local_tasks() {
    let context = block_on(async {
        glib::spawn_future_local(std::future::pending::<()>());
        glib::MainContext::ref_thread_default()
    });
    std::thread::spawn(move || drop(context)).join().unwrap();
}
