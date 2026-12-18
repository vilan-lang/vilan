//! N-API, and the lookup of every node function the addon calls: half of the
//! binding (`uv.rs` is the other), and with it one of the two modules that
//! allow `unsafe`. Everything outside them is safe Rust over the types here.
//!
//! # Looked up, not linked (R8)
//!
//! node exports N-API and libuv from its own executable (`napi_*`, `uv_*`).
//! The addon declares the functions it calls ([`Api`]) and looks each up in
//! the process when node loads it ([`register`]): `dlsym` over the process's
//! global symbols, or `GetProcAddress` on the executable on Windows. So it
//! links against nothing of node's and needs no import library. A function
//! the process does not export, or an N-API version under [`NAPI_VERSION`],
//! refuses the load with a message naming the version needed and the one
//! this node offers (R9).
//!
//! # One environment, one thread
//!
//! The addon serves the main thread's environment and no other: the window
//! system's loop belongs to the main thread, and there is one per process. A
//! second load (a worker) is refused. Every value here is only valid on that
//! thread, inside the handle scope it was made in.
//!
//! # Into JavaScript, and failures out of it
//!
//! [`into_js`] is the one door into JavaScript. Called while JavaScript is on
//! the stack (a callback inside an export, an offscreen frame's drawing), it
//! is a plain call. Called from node's loop (a window event, a frame, an
//! answer: libuv's stack, nothing of JavaScript under it) it opens a CALLBACK
//! SCOPE, so promise continuations and `process.nextTick` run when it closes,
//! before the host goes on (a frame's continuations before its present: the
//! loop's rules in gfx-dev-host.md 3.5).
//!
//! A throw is the program's failure, and it must reach node OUTSIDE the
//! window system's callback (rule 5): node ends the process when an error
//! goes uncaught, and doing that inside a window procedure is a crash on
//! Windows. So a throw from node's loop is KEPT ([`take_failure`]), and the
//! Rust caller unwinds with [`JsThrew`]; the driver reports it once it has
//! left the window system ([`report_failure`]). A throw under an export stays
//! pending and unwinds the same way to that export, which hands it back to
//! its JavaScript caller. What escapes a callback later (a rejected promise
//! nobody handles, a throw in a `nextTick`) goes to node's uncaught path,
//! which the loader points here for the duration ([`enter_episode`]).
//!
//! # Safety of the calls
//!
//! Every `unsafe { (api().napi_*)(..) }` here rests on one invariant, stated
//! once rather than at each of some seventy calls: the pointer is node's own
//! function of that name, resolved at load with the signature N-API's header
//! gives it ([`Api`]); it is called on the main thread, with the environment
//! node handed [`register`], on values made in a handle scope still open, and
//! with out-pointers to locals of the declared type. A call with more to it
//! (memory node hands over, a value cast back from an external, a finalizer)
//! carries its own `SAFETY:` comment.
//!
//! # References are released later
//!
//! A [`Function`]'s reference is released by the NEXT call into this module
//! after it is dropped, never by its `Drop`: a closure the host proper holds
//! may be dropped anywhere, a thread-local's destructor at the process's exit
//! included, where node is already gone (rule 4).

#![allow(
    unsafe_code,
    reason = "the binding to node: every N-API and libuv call is foreign"
)]

use std::any::Any;
use std::cell::Cell;
use std::ffi::{CString, c_char, c_void};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

pub(crate) type RawEnv = *mut c_void;
pub(crate) type RawValue = *mut c_void;
type RawRef = *mut c_void;
type RawInfo = *mut c_void;
type RawScope = *mut c_void;
type RawCallbackScope = *mut c_void;
type RawAsyncContext = *mut c_void;
type RawDeferred = *mut c_void;
type Status = i32;
type Callback = unsafe extern "C" fn(RawEnv, RawInfo) -> RawValue;
type Finalize = unsafe extern "C" fn(RawEnv, *mut c_void, *mut c_void);
pub(crate) type RawLoop = *mut c_void;
pub(crate) type RawHandle = *mut c_void;
pub(crate) type HandleCallback = unsafe extern "C" fn(RawHandle);
#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
pub(crate) type PollCallback = unsafe extern "C" fn(RawHandle, i32, i32);

/// The N-API version the addon needs: node 18's, the toolchain's floor
/// (`npm/meta/package.json`'s `engines`). Type tags on externals are the
/// newest thing it uses (N-API 8).
pub(crate) const NAPI_VERSION: u32 = 8;

const OK: Status = 0;

/// `napi_valuetype`'s values this module reads.
const TYPE_UNDEFINED: i32 = 0;
const TYPE_NUMBER: i32 = 3;
const TYPE_FUNCTION: i32 = 7;

/// `napi_typedarray_type`'s `uint8_array`.
const UINT8_ARRAY: i32 = 1;

#[repr(C)]
struct NodeVersion {
    major: u32,
    minor: u32,
    patch: u32,
    release: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TypeTag {
    lower: u64,
    upper: u64,
}

/// Declares the node functions the addon calls: one field of [`Api`] each,
/// filled by looking the name up in the process.
macro_rules! node_functions {
    ($( fn $name:ident ( $($argument:ident : $type:ty),* $(,)? ) -> $output:ty; )*) => {
        #[allow(non_snake_case, reason = "each field is the C function's own name")]
        pub(crate) struct Api {
            $( pub(crate) $name: unsafe extern "C" fn($($type),*) -> $output, )*
        }

        impl Api {
            /// Every function, or the name of the first the process does not
            /// export.
            fn resolve() -> Result<Api, &'static str> {
                Ok(Api {
                    $( $name: {
                        let address = lookup(concat!(stringify!($name), "\0"))?;
                        // SAFETY: the symbol is node's function of this name,
                        // whose C signature is the one declared here
                        // (`node_api.h`, `js_native_api.h`, `uv.h`).
                        unsafe {
                            std::mem::transmute::<
                                *mut c_void,
                                unsafe extern "C" fn($($type),*) -> $output,
                            >(address)
                        }
                    }, )*
                })
            }
        }
    };
}

node_functions! {
    fn napi_throw_error(env: RawEnv, code: *const c_char, message: *const c_char) -> Status;
    fn napi_create_error(env: RawEnv, code: RawValue, message: RawValue, result: *mut RawValue) -> Status;
    fn napi_is_exception_pending(env: RawEnv, result: *mut bool) -> Status;
    fn napi_get_and_clear_last_exception(env: RawEnv, result: *mut RawValue) -> Status;
    fn napi_fatal_exception(env: RawEnv, error: RawValue) -> Status;
    fn napi_create_function(env: RawEnv, name: *const c_char, length: usize, callback: Callback, data: *mut c_void, result: *mut RawValue) -> Status;
    fn napi_set_named_property(env: RawEnv, object: RawValue, name: *const c_char, value: RawValue) -> Status;
    fn napi_get_named_property(env: RawEnv, object: RawValue, name: *const c_char, result: *mut RawValue) -> Status;
    fn napi_get_cb_info(env: RawEnv, info: RawInfo, count: *mut usize, values: *mut RawValue, this: *mut RawValue, data: *mut *mut c_void) -> Status;
    fn napi_typeof(env: RawEnv, value: RawValue, result: *mut i32) -> Status;
    fn napi_get_value_double(env: RawEnv, value: RawValue, result: *mut f64) -> Status;
    fn napi_get_value_bool(env: RawEnv, value: RawValue, result: *mut bool) -> Status;
    fn napi_get_value_string_utf16(env: RawEnv, value: RawValue, buffer: *mut u16, size: usize, result: *mut usize) -> Status;
    fn napi_create_double(env: RawEnv, value: f64, result: *mut RawValue) -> Status;
    fn napi_get_boolean(env: RawEnv, value: bool, result: *mut RawValue) -> Status;
    fn napi_create_string_utf8(env: RawEnv, text: *const c_char, length: usize, result: *mut RawValue) -> Status;
    fn napi_get_undefined(env: RawEnv, result: *mut RawValue) -> Status;
    fn napi_create_object(env: RawEnv, result: *mut RawValue) -> Status;
    fn napi_create_array_with_length(env: RawEnv, length: usize, result: *mut RawValue) -> Status;
    fn napi_set_element(env: RawEnv, array: RawValue, index: u32, value: RawValue) -> Status;
    fn napi_is_typedarray(env: RawEnv, value: RawValue, result: *mut bool) -> Status;
    fn napi_get_typedarray_info(env: RawEnv, value: RawValue, kind: *mut i32, length: *mut usize, data: *mut *mut c_void, buffer: *mut RawValue, offset: *mut usize) -> Status;
    fn napi_create_arraybuffer(env: RawEnv, length: usize, data: *mut *mut c_void, result: *mut RawValue) -> Status;
    fn napi_create_typedarray(env: RawEnv, kind: i32, length: usize, buffer: RawValue, offset: usize, result: *mut RawValue) -> Status;
    fn napi_create_external(env: RawEnv, data: *mut c_void, finalize: Finalize, hint: *mut c_void, result: *mut RawValue) -> Status;
    fn napi_get_value_external(env: RawEnv, value: RawValue, result: *mut *mut c_void) -> Status;
    fn napi_type_tag_object(env: RawEnv, value: RawValue, tag: *const TypeTag) -> Status;
    fn napi_check_object_type_tag(env: RawEnv, value: RawValue, tag: *const TypeTag, result: *mut bool) -> Status;
    fn napi_create_reference(env: RawEnv, value: RawValue, count: u32, result: *mut RawRef) -> Status;
    fn napi_delete_reference(env: RawEnv, reference: RawRef) -> Status;
    fn napi_get_reference_value(env: RawEnv, reference: RawRef, result: *mut RawValue) -> Status;
    fn napi_call_function(env: RawEnv, receiver: RawValue, function: RawValue, count: usize, values: *const RawValue, result: *mut RawValue) -> Status;
    fn napi_async_init(env: RawEnv, resource: RawValue, name: RawValue, result: *mut RawAsyncContext) -> Status;
    fn napi_open_handle_scope(env: RawEnv, result: *mut RawScope) -> Status;
    fn napi_close_handle_scope(env: RawEnv, scope: RawScope) -> Status;
    fn napi_open_callback_scope(env: RawEnv, resource: RawValue, context: RawAsyncContext, result: *mut RawCallbackScope) -> Status;
    fn napi_close_callback_scope(env: RawEnv, scope: RawCallbackScope) -> Status;
    fn napi_create_promise(env: RawEnv, deferred: *mut RawDeferred, promise: *mut RawValue) -> Status;
    fn napi_resolve_deferred(env: RawEnv, deferred: RawDeferred, value: RawValue) -> Status;
    fn napi_get_uv_event_loop(env: RawEnv, result: *mut RawLoop) -> Status;
    fn napi_add_env_cleanup_hook(env: RawEnv, hook: unsafe extern "C" fn(*mut c_void), argument: *mut c_void) -> Status;

    fn uv_handle_size(kind: i32) -> usize;
    fn uv_prepare_init(event_loop: RawLoop, handle: RawHandle) -> i32;
    fn uv_prepare_start(handle: RawHandle, callback: HandleCallback) -> i32;
    fn uv_prepare_stop(handle: RawHandle) -> i32;
    fn uv_update_time(event_loop: RawLoop) -> ();
    fn uv_timer_init(event_loop: RawLoop, handle: RawHandle) -> i32;
    fn uv_timer_start(handle: RawHandle, callback: HandleCallback, timeout: u64, repeat: u64) -> i32;
    fn uv_timer_stop(handle: RawHandle) -> i32;
    fn uv_async_init(event_loop: RawLoop, handle: RawHandle, callback: HandleCallback) -> i32;
    fn uv_async_send(handle: RawHandle) -> i32;
    fn uv_ref(handle: RawHandle) -> ();
    fn uv_unref(handle: RawHandle) -> ();
}

/// The readiness wait on a descriptor: Linux and the BSDs, where the window
/// system's loop has one (`uv.rs`).
#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
#[derive(Clone, Copy)]
#[allow(non_snake_case, reason = "each field is the C function's own name")]
pub(crate) struct PollApi {
    pub(crate) uv_poll_init: unsafe extern "C" fn(RawLoop, RawHandle, i32) -> i32,
    pub(crate) uv_poll_start: unsafe extern "C" fn(RawHandle, i32, PollCallback) -> i32,
    pub(crate) uv_poll_stop: unsafe extern "C" fn(RawHandle) -> i32,
}

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
impl PollApi {
    fn resolve() -> Result<PollApi, &'static str> {
        // SAFETY: as `Api::resolve`: node's functions of these names, with
        // `uv.h`'s signatures.
        unsafe {
            Ok(PollApi {
                uv_poll_init: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(RawLoop, RawHandle, i32) -> i32,
                >(lookup("uv_poll_init\0")?),
                uv_poll_start: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(RawHandle, i32, PollCallback) -> i32,
                >(lookup("uv_poll_start\0")?),
                uv_poll_stop: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(RawHandle) -> i32,
                >(lookup("uv_poll_stop\0")?),
            })
        }
    }
}

static API: OnceLock<Api> = OnceLock::new();

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
static POLL_API: OnceLock<PollApi> = OnceLock::new();

/// The node functions, looked up at load.
pub(crate) fn api() -> &'static Api {
    API.get()
        .expect("the addon's functions are looked up when node loads it")
}

#[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
pub(crate) fn poll_api() -> &'static PollApi {
    POLL_API
        .get()
        .expect("the addon's functions are looked up when node loads it")
}

/// The address of `name` (NUL-terminated) in this process, or its name
/// without the NUL when there is none.
fn lookup(name: &'static str) -> Result<*mut c_void, &'static str> {
    let found = symbol(name);
    if found.is_null() {
        Err(&name[..name.len() - 1])
    } else {
        Ok(found)
    }
}

#[cfg(unix)]
fn symbol(name: &'static str) -> *mut c_void {
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    // `RTLD_DEFAULT`: every global symbol of the process, node's executable
    // first. It is a null handle on Linux and the BSDs and -2 on macOS.
    #[cfg(target_vendor = "apple")]
    let everywhere = -2isize as *mut c_void;
    #[cfg(not(target_vendor = "apple"))]
    let everywhere = null_mut();
    // SAFETY: `name` is NUL-terminated and lives for the program.
    unsafe { dlsym(everywhere, name.as_ptr().cast()) }
}

#[cfg(windows)]
fn symbol(name: &'static str) -> *mut c_void {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    // SAFETY: a null name is the executable that started the process (node,
    // whose exports these are), and `name` is NUL-terminated.
    unsafe { GetProcAddress(GetModuleHandleW(null()), name.as_ptr().cast()) }
}

// ------------------------------------------------------------- the state ---

thread_local! {
    /// The environment the addon serves, from its load.
    static ENV: Cell<RawEnv> = const { Cell::new(null_mut()) };
    /// node is still there to call: false once its environment is torn
    /// down, or the process is exiting ([`shut`]).
    static ALIVE: Cell<bool> = const { Cell::new(false) };
    /// How many exports are running, one inside another's callback
    /// included: 0 when the call comes from node's loop.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    /// The resource and context every callback scope is opened with.
    static RESOURCE: Cell<(RawRef, RawAsyncContext)> = const { Cell::new((null_mut(), null_mut())) };
    /// The loader's hooks (`loader.cjs`): `enter`, `leave`, `exit`.
    static HOOKS: Cell<RawRef> = const { Cell::new(null_mut()) };
    /// Inside an episode (node's loop called the addon, which may call
    /// JavaScript): whether the loader's capture of uncaught errors is ours.
    static EPISODE: Cell<Episode> = const { Cell::new(Episode::Outside) };
    /// The program's error, kept until the driver reports it.
    static FAILURE: Cell<RawRef> = const { Cell::new(null_mut()) };
    /// `process.exit(code)` asked for inside an episode: the code, kept.
    static EXIT: Cell<Option<Option<f64>>> = const { Cell::new(None) };
    /// An export was called since [`take_called`] last answered.
    static CALLED: Cell<bool> = const { Cell::new(false) };
    /// The exports, as the table (`exports.rs`) gave them at load.
    static EXPORTS: Cell<&'static [Export]> = const { Cell::new(&[]) };
}

/// References dropped and not yet released, as addresses: a `Drop` anywhere
/// (a thread-local's destructor included) only records it here.
static RELEASED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Episode {
    Outside,
    /// Started; JavaScript not yet called.
    Started,
    /// JavaScript called, the loader's capture in place: `true` when the
    /// capture is ours to take down.
    Entered(bool),
}

fn env() -> RawEnv {
    ENV.with(Cell::get)
}

/// Whether node can be called: loaded, and not torn down.
pub(crate) fn alive() -> bool {
    ALIVE.with(Cell::get)
}

/// Whether an export was called since the last time this answered.
pub(crate) fn take_called() -> bool {
    CALLED.with(|called| called.replace(false))
}

/// node is going: nothing calls it again. References still held are leaked.
pub(crate) fn shut() {
    ALIVE.with(|alive| alive.set(false));
}

/// Whether the addon runs under an export: JavaScript is on the stack.
pub(crate) fn under_javascript() -> bool {
    DEPTH.with(Cell::get) > 0
}

/// How deep the exports running now nest.
pub(crate) fn depth() -> u32 {
    DEPTH.with(Cell::get)
}

/// What a call into JavaScript that threw unwinds with: the exception is
/// pending for the export below (under JavaScript) or kept for the driver
/// (from node's loop).
pub(crate) struct JsThrew;

/// A failure an export raises as a JavaScript `Error` with this message.
fn panic_message(payload: &(dyn Any + Send)) -> Option<String> {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|text| text.to_string()))
}

/// Silences Rust's report of the panics that are failures the addon hands to
/// node as errors: [`JsThrew`] and the host proper's own (a `String`). Any
/// other panic is reported as before.
fn quiet_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |information| {
        let payload = information.payload();
        if payload.is::<JsThrew>() || payload.is::<String>() || payload.is::<&str>() {
            return;
        }
        previous(information);
    }));
}

// ------------------------------------------------------------------ load ---

/// One export: its name and its body.
pub(crate) struct Export {
    pub(crate) name: &'static str,
    pub(crate) body: fn(&Arguments) -> Out,
}

/// What the addon does when node loads it: the table of exports, and the
/// setup to run once the functions are found.
pub(crate) struct Module {
    pub(crate) exports: &'static [Export],
    pub(crate) properties: &'static [(&'static str, &'static str)],
    pub(crate) loaded: fn(),
    pub(crate) cleanup: fn(),
}

/// The entry point node calls on load (`napi_register_module_v1`): looks up
/// every function, checks the N-API version, and fills `exports`. A
/// refusal throws with both versions named.
pub(crate) fn register(raw_env: RawEnv, exports: RawValue, module: &Module) -> RawValue {
    let refusal = match API.get() {
        Some(_) if ENV.with(Cell::get) != raw_env => Some(
            "the `std::gfx` dev host serves one node environment, the main thread's, and \
             was loaded into a second (a worker)"
                .to_string(),
        ),
        Some(_) => None,
        None => resolve(raw_env).err(),
    };
    if let Some(refusal) = refusal {
        throw_at_load(raw_env, &refusal);
        return null_mut();
    }
    ENV.with(|env| env.set(raw_env));
    ALIVE.with(|alive| alive.set(true));
    EXPORTS.with(|table| table.set(module.exports));
    quiet_panics();
    scoped(|| {
        for (index, export) in module.exports.iter().enumerate() {
            let name = CString::new(export.name).expect("an export's name has no NUL");
            let mut function = null_mut();
            check(unsafe {
                (api().napi_create_function)(
                    raw_env,
                    name.as_ptr(),
                    export.name.len(),
                    trampoline,
                    index as *mut c_void,
                    &mut function,
                )
            });
            set_property(exports, export.name, function);
        }
        for (name, value) in module.properties {
            set_property(exports, name, Out::Text(value.to_string()).into_raw());
        }
        // The resource every callback scope runs as: its async context.
        let mut resource = null_mut();
        check(unsafe { (api().napi_create_object)(raw_env, &mut resource) });
        let name = Out::Text("vilan-gfx".to_string()).into_raw();
        let mut context = null_mut();
        check(unsafe { (api().napi_async_init)(raw_env, resource, name, &mut context) });
        let mut reference = null_mut();
        check(unsafe { (api().napi_create_reference)(raw_env, resource, 1, &mut reference) });
        RESOURCE.with(|cell| cell.set((reference, context)));
    });
    CLEANUP.with(|cleanup| cleanup.set(Some(module.cleanup)));
    check(unsafe { (api().napi_add_env_cleanup_hook)(raw_env, on_cleanup, null_mut()) });
    (module.loaded)();
    exports
}

thread_local! {
    static CLEANUP: Cell<Option<fn()>> = const { Cell::new(None) };
}

/// node's environment is being torn down: the driver lets go, and nothing
/// calls node again.
unsafe extern "C" fn on_cleanup(_argument: *mut c_void) {
    if let Some(cleanup) = CLEANUP.with(Cell::get) {
        let _ = catch_unwind(cleanup);
    }
    shut();
}

/// Looks every function up and checks the version, or says why not.
fn resolve(raw_env: RawEnv) -> Result<(), String> {
    let offered = offered_version(raw_env);
    let refuse = |what: String| {
        format!(
            "the `std::gfx` dev host needs N-API {NAPI_VERSION} (node 18 or later), and this \
             node {what}"
        )
    };
    let offered = match offered {
        Some((napi, node)) if napi < NAPI_VERSION => {
            return Err(refuse(format!("({node}) offers N-API {napi}")));
        }
        Some((napi, node)) => format!("({node}, N-API {napi})"),
        None => "(of an unknown version)".to_string(),
    };
    let api = Api::resolve()
        .map_err(|missing| refuse(format!("{offered} does not export `{missing}`")))?;
    let _ = API.set(api);
    #[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
    {
        let poll = PollApi::resolve()
            .map_err(|missing| refuse(format!("{offered} does not export `{missing}`")))?;
        let _ = POLL_API.set(poll);
    }
    Ok(())
}

/// node's N-API version and release, asked before anything else is looked
/// up: `None` when even that cannot be asked.
fn offered_version(raw_env: RawEnv) -> Option<(u32, String)> {
    let get_version = lookup("napi_get_version\0").ok()?;
    let get_node_version = lookup("napi_get_node_version\0").ok()?;
    // SAFETY: node's functions of these names (N-API 1), with these
    // signatures; the version struct is node's own and static.
    unsafe {
        let get_version = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(RawEnv, *mut u32) -> Status,
        >(get_version);
        let get_node_version = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(RawEnv, *mut *const NodeVersion) -> Status,
        >(get_node_version);
        let mut napi = 0;
        if get_version(raw_env, &mut napi) != OK {
            return None;
        }
        let mut node: *const NodeVersion = null();
        // `as_ref` is the null test: a node that answers OK and hands back
        // no struct reads as an unknown release, not as a dereference.
        let answered = get_node_version(raw_env, &mut node) == OK;
        let release = match node.as_ref().filter(|_| answered) {
            Some(node) => format!("v{}.{}.{}", node.major, node.minor, node.patch),
            None => "unknown".to_string(),
        };
        Some((napi, release))
    }
}

/// Throws `message` from the load, with what the process offers: only
/// `napi_throw_error` is needed, and it is N-API 1.
fn throw_at_load(raw_env: RawEnv, message: &str) {
    let Ok(throw) = lookup("napi_throw_error\0") else {
        return;
    };
    let message = CString::new(message).unwrap_or_default();
    // SAFETY: node's `napi_throw_error`, with its signature.
    unsafe {
        let throw = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(RawEnv, *const c_char, *const c_char) -> Status,
        >(throw);
        throw(raw_env, null(), message.as_ptr());
    }
}

/// A status that is not `napi_ok` from a call that cannot fail but by a bug
/// here (a wrong argument): a failure, raised as one.
fn check(status: Status) {
    if status != OK {
        std::panic::panic_any(format!(
            "the `std::gfx` dev host: an N-API call failed with status {status}"
        ));
    }
}

fn set_property(object: RawValue, name: &str, value: RawValue) {
    let name = CString::new(name).expect("a property name has no NUL");
    check(unsafe { (api().napi_set_named_property)(env(), object, name.as_ptr(), value) });
}

/// Runs `body` inside a handle scope of its own.
fn scoped<R>(body: impl FnOnce() -> R) -> R {
    let mut scope = null_mut();
    check(unsafe { (api().napi_open_handle_scope)(env(), &mut scope) });
    let result = catch_unwind(AssertUnwindSafe(body));
    unsafe { (api().napi_close_handle_scope)(env(), scope) };
    result.unwrap_or_else(|payload| resume_unwind(payload))
}

// --------------------------------------------------------------- exports ---

/// The one C function behind every export: reads its index, runs it, and
/// turns what it answered (or how it failed) into JavaScript's terms.
unsafe extern "C" fn trampoline(raw_env: RawEnv, info: RawInfo) -> RawValue {
    CALLED.with(|called| called.set(true));
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        release_dropped();
        let mut count = MAXIMUM_ARGUMENTS;
        let mut values = [null_mut(); MAXIMUM_ARGUMENTS];
        let mut data = null_mut();
        check(unsafe {
            (api().napi_get_cb_info)(
                raw_env,
                info,
                &mut count,
                values.as_mut_ptr(),
                null_mut(),
                &mut data,
            )
        });
        let export = EXPORTS.with(|table| &table.get()[data as usize]);
        let arguments = Arguments {
            values,
            count: count.min(MAXIMUM_ARGUMENTS),
            export: export.name,
        };
        DEPTH.with(|depth| depth.set(depth.get() + 1));
        let answered = catch_unwind(AssertUnwindSafe(|| (export.body)(&arguments).into_raw()));
        DEPTH.with(|depth| depth.set(depth.get() - 1));
        answered.unwrap_or_else(|payload| resume_unwind(payload))
    }));
    match outcome {
        Ok(value) => value,
        // JavaScript threw under this export: its exception is pending, and
        // goes back to the caller as it is.
        Err(payload) if payload.is::<JsThrew>() => null_mut(),
        Err(payload) => {
            let message = panic_message(&*payload)
                .unwrap_or_else(|| "the `std::gfx` dev host failed".to_string());
            let message = CString::new(message.replace('\0', " ")).unwrap_or_default();
            unsafe { (api().napi_throw_error)(raw_env, null(), message.as_ptr()) };
            null_mut()
        }
    }
}

/// The most arguments an export takes (`__gfx_rectangle`'s thirty), with room.
const MAXIMUM_ARGUMENTS: usize = 32;

/// An export's arguments, read by position as the extern's types.
pub(crate) struct Arguments {
    values: [RawValue; MAXIMUM_ARGUMENTS],
    count: usize,
    export: &'static str,
}

impl Arguments {
    fn value(&self, index: usize) -> RawValue {
        if index >= self.count {
            self.wrong(index, "missing");
        }
        self.values[index]
    }

    fn wrong(&self, index: usize, what: &str) -> ! {
        std::panic::panic_any(format!(
            "`{}`'s argument {index} is {what}: the call does not match `std::gfx`'s extern",
            self.export
        ))
    }

    fn kind(&self, index: usize) -> i32 {
        let mut kind = 0;
        check(unsafe { (api().napi_typeof)(env(), self.value(index), &mut kind) });
        kind
    }

    /// A number (`f64`).
    pub(crate) fn number(&self, index: usize) -> f64 {
        if self.kind(index) != TYPE_NUMBER {
            self.wrong(index, "not a number");
        }
        let mut number = 0.0;
        check(unsafe { (api().napi_get_value_double)(env(), self.value(index), &mut number) });
        number
    }

    /// An `i32`: a JavaScript number holding one.
    pub(crate) fn integer(&self, index: usize) -> i32 {
        self.number(index) as i32
    }

    /// A `u32`: a JavaScript number holding one.
    pub(crate) fn unsigned(&self, index: usize) -> u32 {
        self.number(index) as u32
    }

    pub(crate) fn boolean(&self, index: usize) -> bool {
        let mut value = false;
        if unsafe { (api().napi_get_value_bool)(env(), self.value(index), &mut value) } != OK {
            self.wrong(index, "not a boolean");
        }
        value
    }

    /// A string, converted at the edge from JavaScript's UTF-16 to UTF-8. A
    /// lone surrogate (which no UTF-8 string can hold) becomes U+FFFD.
    pub(crate) fn text(&self, index: usize) -> String {
        let value = self.value(index);
        let mut length = 0;
        if unsafe { (api().napi_get_value_string_utf16)(env(), value, null_mut(), 0, &mut length) }
            != OK
        {
            self.wrong(index, "not a string");
        }
        let mut units = vec![0u16; length + 1];
        check(unsafe {
            (api().napi_get_value_string_utf16)(
                env(),
                value,
                units.as_mut_ptr(),
                units.len(),
                &mut length,
            )
        });
        units.truncate(length);
        String::from_utf16_lossy(&units)
    }

    /// `Bytes`: a `Uint8Array` (a `Buffer` is one), its bytes copied out.
    pub(crate) fn bytes(&self, index: usize) -> Vec<u8> {
        let value = self.value(index);
        let mut is_typed = false;
        check(unsafe { (api().napi_is_typedarray)(env(), value, &mut is_typed) });
        if !is_typed {
            self.wrong(index, "not a Uint8Array");
        }
        let (mut kind, mut length, mut data, mut offset) = (0, 0, null_mut(), 0);
        check(unsafe {
            (api().napi_get_typedarray_info)(
                env(),
                value,
                &mut kind,
                &mut length,
                &mut data,
                null_mut(),
                &mut offset,
            )
        });
        if kind != UINT8_ARRAY {
            self.wrong(index, "not a Uint8Array");
        }
        if length == 0 {
            return Vec::new();
        }
        // SAFETY: `data` points at the array's first element (node adds the
        // offset) and holds `length` bytes, alive for this call.
        unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) }.to_vec()
    }

    /// A closure (`|| void`): a reference to the function, kept until it is
    /// dropped.
    pub(crate) fn function(&self, index: usize) -> Function {
        if self.kind(index) != TYPE_FUNCTION {
            self.wrong(index, "not a function");
        }
        Function {
            reference: Reference::new(self.value(index)),
        }
    }

    /// A host value of type `T` (an external this addon made), cloned out.
    pub(crate) fn host<T: HostValue>(&self, index: usize) -> T {
        let value = self.value(index);
        let mut tagged = false;
        let tag = T::TAG;
        let checked =
            unsafe { (api().napi_check_object_type_tag)(env(), value, &tag, &mut tagged) };
        if checked != OK || !tagged {
            self.wrong(index, &format!("not a `{}`", T::NAME));
        }
        let mut data = null_mut();
        check(unsafe { (api().napi_get_value_external)(env(), value, &mut data) });
        // SAFETY: the tag says this external was made by `Out::host::<T>`,
        // whose data is a live `Box<T>` until its finalizer runs, and a value
        // being read by this call is not finalized during it. `as_ref` turns
        // an external that carries no data into a refusal: the tag rules it
        // out, and a wrong tag must not become a null dereference.
        match unsafe { data.cast::<T>().as_ref() } {
            Some(host) => host.clone(),
            None => self.wrong(index, &format!("a `{}` with no value behind it", T::NAME)),
        }
    }
}

/// A Rust value that crosses as an external: one of the host values std
/// declares as `external struct`.
pub(crate) trait HostValue: Clone + 'static {
    /// Its name in std, for messages.
    const NAME: &'static str;
    /// The tag that marks an external as one of these.
    const TAG: TypeTag;
}

/// A type tag from the type's name: a distinct, fixed 128-bit value per type.
pub(crate) const fn tag(name: &str) -> TypeTag {
    // FNV-1a, twice with different bases: the tags need only differ from
    // each other and from every other addon's.
    let bytes = name.as_bytes();
    let mut lower: u64 = 0xcbf2_9ce4_8422_2325;
    let mut upper: u64 = 0x6c62_272e_07bb_0142;
    let mut index = 0;
    while index < bytes.len() {
        lower = (lower ^ bytes[index] as u64).wrapping_mul(0x0000_0100_0000_01b3);
        upper = (upper ^ bytes[index] as u64).wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }
    TypeTag { lower, upper }
}

/// What an export answers, made into a JavaScript value on the way out.
pub(crate) enum Out {
    Undefined,
    Number(f64),
    Bool(bool),
    Text(String),
    Bytes(Vec<u8>),
    /// An array: a list, and the runtime's `Result` and `Option` shapes
    /// (`[0, value]`, `[1, error]`, `[1]`).
    List(Vec<Out>),
    /// A host value, made into an external whose finalizer drops it.
    Host(HostBox),
    /// A promise made already.
    Promise(Promise),
}

/// A host value on its way to becoming an external.
pub(crate) struct HostBox {
    data: *mut c_void,
    finalize: Finalize,
    tag: TypeTag,
}

impl Out {
    pub(crate) fn host<T: HostValue>(value: T) -> Out {
        unsafe extern "C" fn finalize<T>(_env: RawEnv, data: *mut c_void, _hint: *mut c_void) {
            // SAFETY: `data` is the `Box<T>` `Out::host` leaked, finalized once.
            drop(unsafe { Box::from_raw(data.cast::<T>()) });
        }
        Out::Host(HostBox {
            data: Box::into_raw(Box::new(value)).cast(),
            finalize: finalize::<T>,
            tag: T::TAG,
        })
    }

    fn into_raw(self) -> RawValue {
        let raw_env = env();
        let mut result = null_mut();
        match self {
            Out::Undefined => check(unsafe { (api().napi_get_undefined)(raw_env, &mut result) }),
            Out::Number(number) => {
                check(unsafe { (api().napi_create_double)(raw_env, number, &mut result) })
            }
            Out::Bool(value) => {
                check(unsafe { (api().napi_get_boolean)(raw_env, value, &mut result) })
            }
            Out::Text(text) => check(unsafe {
                (api().napi_create_string_utf8)(
                    raw_env,
                    text.as_ptr().cast(),
                    text.len(),
                    &mut result,
                )
            }),
            Out::Bytes(bytes) => {
                let mut data = null_mut();
                let mut buffer = null_mut();
                check(unsafe {
                    (api().napi_create_arraybuffer)(raw_env, bytes.len(), &mut data, &mut buffer)
                });
                if !bytes.is_empty() {
                    // SAFETY: the new buffer holds `bytes.len()` bytes at `data`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast(), bytes.len())
                    };
                }
                check(unsafe {
                    (api().napi_create_typedarray)(
                        raw_env,
                        UINT8_ARRAY,
                        bytes.len(),
                        buffer,
                        0,
                        &mut result,
                    )
                });
            }
            Out::List(items) => {
                check(unsafe {
                    (api().napi_create_array_with_length)(raw_env, items.len(), &mut result)
                });
                for (index, item) in items.into_iter().enumerate() {
                    let item = item.into_raw();
                    check(unsafe { (api().napi_set_element)(raw_env, result, index as u32, item) });
                }
            }
            Out::Host(host) => {
                check(unsafe {
                    (api().napi_create_external)(
                        raw_env,
                        host.data,
                        host.finalize,
                        null_mut(),
                        &mut result,
                    )
                });
                check(unsafe { (api().napi_type_tag_object)(raw_env, result, &host.tag) });
            }
            Out::Promise(promise) => result = promise.value,
        }
        result
    }
}

// ------------------------------------------------------------ references ---

/// A strong reference to a JavaScript value, released after it is dropped
/// (the module's "References are released later").
struct Reference {
    raw: RawRef,
    /// Main thread only.
    _thread: PhantomData<*mut ()>,
}

impl Reference {
    fn new(value: RawValue) -> Reference {
        let mut raw = null_mut();
        check(unsafe { (api().napi_create_reference)(env(), value, 1, &mut raw) });
        Reference {
            raw,
            _thread: PhantomData,
        }
    }

    fn value(&self) -> RawValue {
        let mut value = null_mut();
        check(unsafe { (api().napi_get_reference_value)(env(), self.raw, &mut value) });
        value
    }
}

impl Drop for Reference {
    fn drop(&mut self) {
        RELEASED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(self.raw as usize);
    }
}

/// Releases the references dropped since the last time: on the main thread,
/// while node is there.
pub(crate) fn release_dropped() {
    if !alive() {
        return;
    }
    let dropped = std::mem::take(
        &mut *RELEASED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for raw in dropped {
        unsafe { (api().napi_delete_reference)(env(), raw as RawRef) };
    }
}

/// A JavaScript function the host calls back: a window's frame or event
/// callback, an offscreen frame's drawing.
pub(crate) struct Function {
    reference: Reference,
}

impl Function {
    /// Calls it with no arguments, through [`into_js`]. A throw unwinds with
    /// [`JsThrew`].
    pub(crate) fn call(&self) {
        into_js(|| {
            let mut receiver = null_mut();
            check(unsafe { (api().napi_get_undefined)(env(), &mut receiver) });
            let mut result = null_mut();
            unsafe {
                (api().napi_call_function)(
                    env(),
                    receiver,
                    self.reference.value(),
                    0,
                    null(),
                    &mut result,
                )
            };
        });
    }
}

/// A promise's resolving half.
pub(crate) struct Deferred {
    raw: RawDeferred,
    _thread: PhantomData<*mut ()>,
}

/// A promise made by an export, answered later through its [`Deferred`].
pub(crate) struct Promise {
    value: RawValue,
}

/// A new promise, and the way to resolve it.
pub(crate) fn promise() -> (Promise, Deferred) {
    let mut deferred = null_mut();
    let mut value = null_mut();
    check(unsafe { (api().napi_create_promise)(env(), &mut deferred, &mut value) });
    (
        Promise { value },
        Deferred {
            raw: deferred,
            _thread: PhantomData,
        },
    )
}

impl Deferred {
    /// Resolves the promise with `value`, through [`into_js`]: from node's
    /// loop, its continuations run before this returns.
    pub(crate) fn resolve(self, value: Out) {
        into_js(|| {
            let value = value.into_raw();
            check(unsafe { (api().napi_resolve_deferred)(env(), self.raw, value) });
        });
    }
}

// ---------------------------------------------------------- into the program ---

/// Runs `body`, which calls JavaScript: under an export a plain call; from
/// node's loop inside a callback scope, so continuations run when it closes,
/// and inside the episode the driver opened ([`enter_episode`]). A throw, or
/// a failure node's uncaught path handed to the loader's capture meanwhile,
/// unwinds with [`JsThrew`] (the module's "Into JavaScript").
pub(crate) fn into_js(body: impl FnOnce()) {
    if !alive() {
        return;
    }
    let raw_env = env();
    if under_javascript() {
        scoped(body);
        if exception_pending() {
            std::panic::panic_any(JsThrew);
        }
        return;
    }
    scoped(|| {
        enter_hooks();
        let (resource, context) = RESOURCE.with(Cell::get);
        let mut resource_value = null_mut();
        check(unsafe { (api().napi_get_reference_value)(raw_env, resource, &mut resource_value) });
        let mut scope = null_mut();
        check(unsafe {
            (api().napi_open_callback_scope)(raw_env, resource_value, context, &mut scope)
        });
        body();
        keep_pending_exception();
        // Closing it runs the continuations and `nextTick`s, which may throw
        // too: what escapes them goes to node's uncaught path, which the
        // loader's capture holds while the episode lasts.
        unsafe { (api().napi_close_callback_scope)(raw_env, scope) };
        keep_pending_exception();
    });
    if failed() {
        std::panic::panic_any(JsThrew);
    }
}

fn exception_pending() -> bool {
    let mut pending = false;
    unsafe { (api().napi_is_exception_pending)(env(), &mut pending) };
    pending
}

/// Takes a pending exception off node and keeps it as the program's failure
/// (the first one wins).
fn keep_pending_exception() {
    if !exception_pending() {
        return;
    }
    let mut error = null_mut();
    check(unsafe { (api().napi_get_and_clear_last_exception)(env(), &mut error) });
    keep_failure(error);
}

fn keep_failure(error: RawValue) {
    if FAILURE.with(Cell::get).is_null() {
        let mut raw = null_mut();
        check(unsafe { (api().napi_create_reference)(env(), error, 1, &mut raw) });
        FAILURE.with(|failure| failure.set(raw));
    }
}

/// Whether the program failed, or asked to exit, in this episode.
pub(crate) fn failed() -> bool {
    !FAILURE.with(Cell::get).is_null() || EXIT.with(Cell::get).is_some()
}

/// Keeps `error` as the program's failure: the loader's capture of node's
/// uncaught path, during an episode.
pub(crate) fn fail_with(arguments: &Arguments) {
    keep_failure(arguments.value(0));
}

/// `process.exit(code)` inside an episode: kept, for the driver to carry out
/// once it has left the window system. Answers whether it was kept.
pub(crate) fn defer_exit(arguments: &Arguments) -> bool {
    if EPISODE.with(Cell::get) == Episode::Outside {
        return false;
    }
    let code = (arguments.kind(0) != TYPE_UNDEFINED).then(|| arguments.number(0));
    EXIT.with(|exit| {
        if exit.get().is_none() {
            exit.set(Some(code));
        }
    });
    true
}

/// The loader's hooks (`enter`, `leave`, `exit`), kept for the episodes.
pub(crate) fn attach(arguments: &Arguments) {
    let reference = Reference::new(arguments.value(0));
    // Kept for the process's life: never released.
    HOOKS.with(|hooks| hooks.set(reference.raw));
    std::mem::forget(reference);
}

/// The driver is about to run something of node's loop that may call
/// JavaScript (a pump of the window system, an answer from another thread):
/// an episode starts. Its failures are kept until [`end_episode`].
pub(crate) fn start_episode() {
    EPISODE.with(|episode| episode.set(Episode::Started));
}

/// The first call into JavaScript of an episode points node's uncaught path
/// at the loader's capture (`hooks.enter`), unless the program has a capture
/// of its own.
fn enter_hooks() {
    if EPISODE.with(Cell::get) != Episode::Started {
        return;
    }
    let owned = call_hook("enter", &[]).is_some_and(truthy);
    EPISODE.with(|episode| episode.set(Episode::Entered(owned)));
}

/// The episode is over: the capture comes down (`hooks.leave`).
pub(crate) fn end_episode() {
    let episode = EPISODE.with(|episode| episode.replace(Episode::Outside));
    if episode == Episode::Entered(true) && alive() {
        scoped(|| {
            call_hook("leave", &[]);
        });
    }
}

fn truthy(value: RawValue) -> bool {
    let mut answer = false;
    let status = unsafe { (api().napi_get_value_bool)(env(), value, &mut answer) };
    status == OK && answer
}

/// Calls the loader's hook `name`, if the loader attached its hooks. Inside a
/// handle scope.
fn call_hook(name: &str, arguments: &[RawValue]) -> Option<RawValue> {
    let hooks = HOOKS.with(Cell::get);
    if hooks.is_null() {
        return None;
    }
    let mut object = null_mut();
    check(unsafe { (api().napi_get_reference_value)(env(), hooks, &mut object) });
    let name = CString::new(name).expect("a hook's name has no NUL");
    let mut function = null_mut();
    check(unsafe { (api().napi_get_named_property)(env(), object, name.as_ptr(), &mut function) });
    let mut result = null_mut();
    let status = unsafe {
        (api().napi_call_function)(
            env(),
            object,
            function,
            arguments.len(),
            arguments.as_ptr(),
            &mut result,
        )
    };
    (status == OK).then_some(result)
}

/// What the program's failure was, once the driver has left the window
/// system: an exit asked for, an error thrown, or none.
pub(crate) enum Failure {
    Exit(Option<f64>),
    Error,
    None,
}

/// The failure kept in the episodes since the last report.
pub(crate) fn take_failure() -> Failure {
    if let Some(code) = EXIT.with(|exit| exit.take()) {
        return Failure::Exit(code);
    }
    if FAILURE.with(Cell::get).is_null() {
        Failure::None
    } else {
        Failure::Error
    }
}

/// Reports the program's failure to node, from node's loop and outside the
/// window system: an exit is carried out (`hooks.exit`); an error, or a
/// failure of the host's own (`message`), goes to node's uncaught path,
/// which prints it and ends the process with exit code 1 unless the program
/// listens for it.
pub(crate) fn report_failure(failure: Failure, message: Option<String>) {
    if !alive() {
        return;
    }
    let inside = EPISODE.with(Cell::get) != Episode::Outside;
    trace(&format!(
        "{} reported {}",
        match failure {
            Failure::Exit(_) => "an exit",
            Failure::Error | Failure::None => "a failure",
        },
        if inside {
            "INSIDE the window system's callback"
        } else {
            "outside the window system's callback"
        }
    ));
    let raw_env = env();
    scoped(|| match failure {
        Failure::Exit(code) => {
            let mut argument = null_mut();
            match code {
                Some(code) => {
                    check(unsafe { (api().napi_create_double)(raw_env, code, &mut argument) })
                }
                None => check(unsafe { (api().napi_get_undefined)(raw_env, &mut argument) }),
            }
            FAILURE.with(|failure| failure.set(null_mut()));
            call_hook("exit", &[argument]);
        }
        Failure::Error | Failure::None => {
            let kept = FAILURE.with(|failure| failure.replace(null_mut()));
            let error = if kept.is_null() {
                let message = message
                    .unwrap_or_else(|| "the `std::gfx` dev host failed".to_string())
                    .replace('\0', " ");
                let text = Out::Text(message).into_raw();
                let mut error = null_mut();
                check(unsafe { (api().napi_create_error)(raw_env, null_mut(), text, &mut error) });
                error
            } else {
                let mut error = null_mut();
                check(unsafe { (api().napi_get_reference_value)(raw_env, kept, &mut error) });
                error
            };
            unsafe { (api().napi_fatal_exception)(raw_env, error) };
        }
    });
}

/// The panic payload's meaning for a failure out of the window system's loop
/// or a turn: the program's own (kept already), or the host's, with its
/// message.
pub(crate) fn host_failure_message(payload: &(dyn Any + Send)) -> Option<String> {
    if payload.is::<JsThrew>() {
        None
    } else {
        Some(panic_message(payload).unwrap_or_else(|| "the `std::gfx` dev host failed".to_string()))
    }
}

/// `VILAN_GFX_NODE_TRACE=1`: one line on stderr at each of the moments the
/// rules of the paper's section 3.5 are about (a failure or an exit handed
/// to node, the teardown at exit), so a test on a platform where breaking
/// them does not crash can still see them kept.
pub(crate) fn trace(line: &str) {
    static WANTED: OnceLock<bool> = OnceLock::new();
    let wanted = *WANTED.get_or_init(|| {
        std::env::var_os("VILAN_GFX_NODE_TRACE")
            .is_some_and(|value| !value.is_empty() && value != "0")
    });
    if wanted {
        eprintln!("vilan gfx node: {line}");
    }
}

/// libuv's loop, for `uv.rs`.
pub(crate) fn uv_loop() -> RawLoop {
    let mut event_loop = null_mut();
    check(unsafe { (api().napi_get_uv_event_loop)(env(), &mut event_loop) });
    event_loop
}
