//! The browser-only demo's WebAssembly module (see src/demo.rs and demo/).
//! Build it with demo/build.sh; it only builds for wasm32-unknown-emscripten.
//!
//! The service worker calls these functions. Strings and requests go in
//! through memory it gets from `party_demo_alloc`; an answer stays in this
//! module (`party_demo_output_*`) until the next call.

#[cfg(not(browser))]
compile_error!("party-demo only builds for wasm32-unknown-emscripten: use demo/build.sh");

use std::cell::RefCell;

thread_local! {
    static OUTPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn set_output(bytes: Vec<u8>) {
    OUTPUT.with(|o| *o.borrow_mut() = bytes);
}

/// The bytes the worker wrote at `ptr`, which came from `party_demo_alloc`.
///
/// # Safety
/// `ptr` and `len` must describe memory from `party_demo_alloc`.
unsafe fn input<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: the caller's promise.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

/// `len` bytes for the worker to write a call's input into.
#[unsafe(no_mangle)]
pub extern "C" fn party_demo_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(len.max(1));
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// Gives back memory from `party_demo_alloc`.
///
/// # Safety
/// `ptr` and `len` must be what `party_demo_alloc` was given and returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn party_demo_free(ptr: *mut u8, len: usize) {
    // SAFETY: the caller's promise; capacity matches party_demo_alloc's.
    drop(unsafe { Vec::from_raw_parts(ptr, 0, len.max(1)) });
}

/// Starts the demo with a JSON `party::demo::Config`. 0 on success;
/// otherwise the output holds the reason.
///
/// # Safety
/// `ptr` and `len` must describe memory from `party_demo_alloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn party_demo_start(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: the caller's promise.
    let cfg = unsafe { input(ptr, len) };
    let started = std::panic::catch_unwind(|| {
        let cfg: party::demo::Config = serde_json::from_slice(cfg)?;
        party::demo::start(cfg)
    });
    match started {
        Ok(Ok(())) => {
            set_output(Vec::new());
            0
        }
        Ok(Err(e)) => {
            set_output(format!("{e:#}").into_bytes());
            1
        }
        Err(_) => {
            set_output(b"the demo panicked while starting".to_vec());
            2
        }
    }
}

/// Answers a request (see `party::demo::handle`); the answer is the output.
///
/// # Safety
/// `ptr` and `len` must describe memory from `party_demo_alloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn party_demo_handle(ptr: *const u8, len: usize) {
    // SAFETY: the caller's promise.
    let request = unsafe { input(ptr, len) };
    let answer = std::panic::catch_unwind(|| party::demo::handle(request)).unwrap_or_else(|_| {
        b"{\"status\":500,\"headers\":[[\"content-type\",\"text/plain\"]]}\nThe demo panicked."
            .to_vec()
    });
    set_output(answer);
}

/// Gets the database file ready to save. 0 on success.
#[unsafe(no_mangle)]
pub extern "C" fn party_demo_checkpoint() -> i32 {
    match std::panic::catch_unwind(party::demo::checkpoint) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            set_output(format!("{e:#}").into_bytes());
            1
        }
        Err(_) => 2,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn party_demo_output_ptr() -> *const u8 {
    OUTPUT.with(|o| o.borrow().as_ptr())
}

#[unsafe(no_mangle)]
pub extern "C" fn party_demo_output_len() -> usize {
    OUTPUT.with(|o| o.borrow().len())
}

/// Emscripten runs this when the module loads; the worker calls
/// `party_demo_start` once it has put the saved database in place.
fn main() {}
