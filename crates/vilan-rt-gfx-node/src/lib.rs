//! The JavaScript dev host of `std::gfx` (gfx-dev-host.md, slice S2, RULED):
//! the GPU crate's host proper (`vilan_rt_gfx::host_proper`) as a node addon.
//!
//! - `exports.rs`: one export per `__gfx_*` extern of `vilan/std/src/gfx.vl`,
//!   under its own name, and the few the loader uses.
//! - `driver.rs`: the program's side of the host proper's contract, supplied
//!   by node, and the driver that pumps the window system from node's loop
//!   (design B, and the five rules of the paper's section 3.5).
//! - `napi.rs` and `uv.rs`: the binding to node, the only two modules that
//!   allow `unsafe`.
//! - `loader.cjs` (beside this crate's manifest): what a program loads the
//!   addon through. It checks the versions, and gives the addon the hooks it
//!   needs to keep a program's failure, and `process.exit`, out of the window
//!   system's callbacks.

mod driver;
mod exports;
mod napi;
mod uv;

/// What node calls when it loads the addon.
#[allow(unsafe_code, reason = "node looks this symbol up by name")]
#[unsafe(no_mangle)]
pub extern "C" fn napi_register_module_v1(
    env: napi::RawEnv,
    exports: napi::RawValue,
) -> napi::RawValue {
    let module = napi::Module {
        exports: exports::EXPORTS,
        properties: exports::PROPERTIES,
        loaded: driver::loaded,
        cleanup: driver::teardown,
    };
    match std::panic::catch_unwind(|| napi::register(env, exports, &module)) {
        Ok(exports) => exports,
        // Nothing may unwind into node.
        Err(_) => std::ptr::null_mut(),
    }
}
