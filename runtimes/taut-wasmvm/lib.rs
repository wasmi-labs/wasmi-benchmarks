#![crate_type = "dylib"]
#![cfg(any(feature = "jit", feature = "interp"))]

use anyhow::{anyhow, bail};
use benchmark_utils::{self as utils, ModuleInstance, Runtime, RuntimeInstance, TestId};
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::{Arc, Once};

/// Raw C-ABI v101 bindings mirroring `include/wasmvm.h`.
#[allow(dead_code)]
mod ffi {
    use std::ffi::{c_char, c_void};

    pub const WASMVM_ABI_VERSION: i32 = 101;

    pub const WASMVM_TIER_INTERPRETER: i32 = -1;
    pub const WASMVM_TIER_AUTO: i32 = 0;
    pub const WASMVM_TIER_1: i32 = 1;
    pub const WASMVM_TIER_2: i32 = 2;

    pub const WASMVM_OK: i32 = 0;
    pub const WASMVM_ERR_INVALID_ARG: i32 = -1;
    pub const WASMVM_ERR_INVALID_HANDLE: i32 = -2;
    pub const WASMVM_ERR_COMPILE: i32 = -3;
    pub const WASMVM_ERR_INSTANTIATE: i32 = -4;
    pub const WASMVM_ERR_NOT_FOUND: i32 = -5;
    pub const WASMVM_ERR_TRAP: i32 = -6;
    pub const WASMVM_ERR_TYPE_MISMATCH: i32 = -7;
    pub const WASMVM_ERR_OOM: i32 = -8;
    pub const WASMVM_ERR_OOB: i32 = -9;
    pub const WASMVM_ERR_BUFFER_TOO_SMALL: i32 = -10;

    pub const WASMVM_VAL_I32: u8 = 1;
    pub const WASMVM_VAL_I64: u8 = 2;
    pub const WASMVM_VAL_F32: u8 = 3;
    pub const WASMVM_VAL_F64: u8 = 4;

    #[repr(C)]
    pub struct WasmvmEngine {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct WasmvmModule {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct WasmvmInstance {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct WasmvmLinker {
        _private: [u8; 0],
    }

    pub type WasmvmHostFunc = unsafe extern "C" fn(
        user_data: *mut c_void,
        nparams: i32,
        param_bits: *const u64,
        nresults: i32,
        result_bits: *mut u64,
    ) -> i32;

    unsafe extern "C" {
        pub fn wasmvm_abi_version() -> i32;
        pub fn wasmvm_engine_new(tier_mode: i32) -> *mut WasmvmEngine;
        pub fn wasmvm_engine_tier(engine: *mut WasmvmEngine) -> i32;
        pub fn wasmvm_engine_free(engine: *mut WasmvmEngine);

        pub fn wasmvm_module_compile(
            engine: *mut WasmvmEngine,
            wasm_ptr: *const u8,
            wasm_len: usize,
        ) -> *mut WasmvmModule;
        pub fn wasmvm_module_free(module: *mut WasmvmModule);

        pub fn wasmvm_linker_new(engine: *mut WasmvmEngine) -> *mut WasmvmLinker;
        pub fn wasmvm_linker_free(linker: *mut WasmvmLinker);
        pub fn wasmvm_linker_define_func(
            linker: *mut WasmvmLinker,
            module_name: *const c_char,
            func_name: *const c_char,
            nparams: i32,
            param_kinds: *const u8,
            nresults: i32,
            result_kinds: *const u8,
            callback_fn: WasmvmHostFunc,
            user_data: *mut c_void,
        ) -> i32;

        pub fn wasmvm_instance_new(module: *mut WasmvmModule) -> *mut WasmvmInstance;
        pub fn wasmvm_instance_new_with_linker(
            module: *mut WasmvmModule,
            linker: *mut WasmvmLinker,
        ) -> *mut WasmvmInstance;
        pub fn wasmvm_instance_free(instance: *mut WasmvmInstance);

        pub fn wasmvm_func_lookup(instance: *mut WasmvmInstance, export_name: *const c_char)
        -> i32;
        pub fn wasmvm_func_call_idx_vals(
            instance: *mut WasmvmInstance,
            func_idx: i32,
            argc: i32,
            arg_kinds: *const u8,
            arg_bits: *const u64,
            max_results: i32,
            out_kinds: *mut u8,
            out_bits: *mut u64,
            out_nresults: *mut i32,
        ) -> i32;

        pub fn wasmvm_memory_size(
            instance: *mut WasmvmInstance,
            export_name: *const c_char,
            out_bytes: *mut usize,
        ) -> i32;
        pub fn wasmvm_memory_read(
            instance: *mut WasmvmInstance,
            export_name: *const c_char,
            offset: u32,
            dst: *mut u8,
            len: usize,
        ) -> i32;
        pub fn wasmvm_memory_write(
            instance: *mut WasmvmInstance,
            export_name: *const c_char,
            offset: u32,
            src: *const u8,
            len: usize,
        ) -> i32;

        pub fn wasmvm_last_trap_code() -> i32;
        pub fn wasmvm_last_error() -> *const c_char;
    }
}

/// Execution tier of the Taut WasmVM runtime.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Tier {
    /// Native JIT backend (`WASMVM_TIER_AUTO`: ARM64 Tier-1 / Kova Tier-2 optimizing JIT).
    #[cfg(feature = "jit")]
    Jit,
    /// Portable register-based WebAssembly interpreter (`WASMVM_TIER_INTERPRETER`).
    #[cfg(feature = "interp")]
    Interp,
}

impl Tier {
    fn tier_mode(self) -> i32 {
        match self {
            #[cfg(feature = "jit")]
            Self::Jit => ffi::WASMVM_TIER_AUTO,
            #[cfg(feature = "interp")]
            Self::Interp => ffi::WASMVM_TIER_INTERPRETER,
        }
    }
}

/// The Taut WasmVM runtime (C-ABI v101).
pub struct TautWasmVm {
    pub tier: Tier,
}

/// Heap-pinned context passed as `user_data` to `wasmvm_linker_define_func`.
///
/// Shared via [`Arc`] between [`TautWasmVmInstance`] and every [`TautWasmVmModule`] instantiated
/// from it, guaranteeing the raw `user_data` pointer remains valid even if the linker/engine is
/// dropped before a live module instance.
struct HostFuncContext {
    func: fn(params: &[utils::Val], results: &mut [utils::Val]),
    param_tys: Box<[utils::ValType]>,
    result_tys: Box<[utils::ValType]>,
}

/// RAII guard for a compiled `wasmvm_module_t*` handle.
struct RawModule(*mut ffi::WasmvmModule);

impl Drop for RawModule {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned non-null handle returned by `wasmvm_module_compile`.
            unsafe { ffi::wasmvm_module_free(self.0) };
        }
    }
}

/// A concrete Taut WasmVM runtime with its engine and linker, produced by [`TautWasmVm::setup`].
struct TautWasmVmInstance {
    engine: *mut ffi::WasmvmEngine,
    linker: *mut ffi::WasmvmLinker,
    has_imports: bool,
    host_contexts: Vec<Arc<HostFuncContext>>,
}

impl Drop for TautWasmVmInstance {
    fn drop(&mut self) {
        if !self.linker.is_null() {
            // SAFETY: `self.linker` is owned by `self` and freed before `host_contexts` drops.
            unsafe { ffi::wasmvm_linker_free(self.linker) };
        }
        if !self.engine.is_null() {
            // SAFETY: `self.engine` is owned by `self` and freed after `self.linker`.
            unsafe { ffi::wasmvm_engine_free(self.engine) };
        }
    }
}

/// An instantiated Taut WasmVM module, produced by [`TautWasmVmInstance::instantiate`].
struct TautWasmVmModule {
    instance: *mut ffi::WasmvmInstance,
    /// Export name -> resolved `func_idx` cache for zero-lookup repeated calls.
    func_cache: HashMap<Box<str>, i32>,
    /// Reusable call marshaling scratch buffers (zero heap allocations on hot calls).
    arg_kinds: Vec<u8>,
    arg_bits: Vec<u64>,
    out_kinds: Vec<u8>,
    out_bits: Vec<u64>,
    /// Kept alive until after `wasmvm_instance_free` completes in [`Drop::drop`].
    _host_contexts: Vec<Arc<HostFuncContext>>,
}

impl Drop for TautWasmVmModule {
    fn drop(&mut self) {
        if !self.instance.is_null() {
            // SAFETY: `self.instance` is uniquely owned by `self` and freed before `_host_contexts`.
            unsafe { ffi::wasmvm_instance_free(self.instance) };
        }
    }
}

static INIT_RUNTIME: Once = Once::new();

fn init_runtime_once() {
    INIT_RUNTIME.call_once(|| {
        // SAFETY: `wasmvm_abi_version` is a pure constant-returning C-ABI query.
        let abi = unsafe { ffi::wasmvm_abi_version() };
        assert_eq!(
            abi,
            ffi::WASMVM_ABI_VERSION,
            "taut-wasmvm: ABI version mismatch (expected {}, linked library reports {abi})",
            ffi::WASMVM_ABI_VERSION
        );
        // If `build.rs` unpacked a companion `libkova.{dylib,so}` and no explicit env override is
        // present, expose it so Tier-2 Kova JIT can locate it without manual environment setup.
        if std::env::var_os("TAUT_WASMVM_LIBKOVA").is_none()
            && std::env::var_os("WASMVM_LIBKOVA").is_none()
            && std::env::var_os("KOVA_LIBKOVA").is_none()
            && std::env::var_os("TAUT_LIBKOVA").is_none()
            && let Some(bundled) = option_env!("WASMVM_BUNDLED_LIBKOVA")
            && std::path::Path::new(bundled).is_file()
        {
            // SAFETY: Performed once inside `Once::call_once` during runtime initialization.
            unsafe { std::env::set_var("TAUT_WASMVM_LIBKOVA", bundled) };
        }
    });
}

impl Runtime for TautWasmVm {
    fn id(&self) -> &'static str {
        match self.tier {
            #[cfg(feature = "jit")]
            Tier::Jit => "taut-wasmvm.jit",
            #[cfg(feature = "interp")]
            Tier::Interp => "taut-wasmvm.interpreter",
        }
    }

    fn setup(&self, id: TestId) -> Option<Box<dyn RuntimeInstance>> {
        if !self.can_run(id) {
            return None;
        }
        Some(Box::new(TautWasmVmInstance::new(self.tier.tier_mode())))
    }
}

impl TautWasmVm {
    fn can_run(&self, _id: TestId) -> bool {
        true
    }
}

impl TautWasmVmInstance {
    fn new(tier_mode: i32) -> Self {
        init_runtime_once();
        // SAFETY: `wasmvm_engine_new` returns a newly owned handle or NULL on failure.
        let engine = unsafe { ffi::wasmvm_engine_new(tier_mode) };
        assert!(
            !engine.is_null(),
            "taut-wasmvm: wasmvm_engine_new({tier_mode}) failed: {}",
            last_error_string()
        );
        // SAFETY: `engine` is valid and owned by `Self`.
        let actual_tier = unsafe { ffi::wasmvm_engine_tier(engine) };
        if actual_tier != tier_mode {
            // SAFETY: Free `engine` before panicking so no handle leaks.
            unsafe { ffi::wasmvm_engine_free(engine) };
            panic!("taut-wasmvm: engine tier mismatch (requested {tier_mode}, got {actual_tier})");
        }
        // SAFETY: `engine` is valid and owned by `Self`.
        let linker = unsafe { ffi::wasmvm_linker_new(engine) };
        if linker.is_null() {
            let err = last_error_string();
            // SAFETY: Free `engine` before panicking so no handle leaks.
            unsafe { ffi::wasmvm_engine_free(engine) };
            panic!("taut-wasmvm: wasmvm_linker_new failed: {err}");
        }
        Self {
            engine,
            linker,
            has_imports: false,
            host_contexts: Vec::new(),
        }
    }
}

impl RuntimeInstance for TautWasmVmInstance {
    fn link_func(
        &mut self,
        module: &str,
        name: &str,
        ty: utils::FuncType,
        func: fn(params: &[utils::Val], results: &mut [utils::Val]),
    ) {
        let mod_cstr = CString::new(module).expect("taut-wasmvm: module name contains NUL byte");
        let name_cstr = CString::new(name).expect("taut-wasmvm: func name contains NUL byte");

        let param_kinds: Vec<u8> = ty.params().iter().copied().map(val_type_to_kind).collect();
        let result_kinds: Vec<u8> = ty.results().iter().copied().map(val_type_to_kind).collect();

        let ctx = Arc::new(HostFuncContext {
            func,
            param_tys: ty.params().into(),
            result_tys: ty.results().into(),
        });
        let user_data = Arc::as_ptr(&ctx) as *mut c_void;

        let nparams = i32::try_from(param_kinds.len()).expect("taut-wasmvm: too many host params");
        let nresults =
            i32::try_from(result_kinds.len()).expect("taut-wasmvm: too many host results");
        let param_ptr = if param_kinds.is_empty() {
            ptr::null()
        } else {
            param_kinds.as_ptr()
        };
        let result_ptr = if result_kinds.is_empty() {
            ptr::null()
        } else {
            result_kinds.as_ptr()
        };

        // SAFETY: `self.linker` is valid; C strings and kind slices live for the duration of the
        // call (copied by `wasmvm_linker_define_func`); `user_data` points to `ctx` which is
        // retained in `self.host_contexts` and cloned into every instantiated module.
        let status = unsafe {
            ffi::wasmvm_linker_define_func(
                self.linker,
                mod_cstr.as_ptr(),
                name_cstr.as_ptr(),
                nparams,
                param_ptr,
                nresults,
                result_ptr,
                host_func_trampoline,
                user_data,
            )
        };
        assert_eq!(
            status,
            ffi::WASMVM_OK,
            "taut-wasmvm: wasmvm_linker_define_func({module}::{name}) failed (status={status}): {}",
            last_error_string()
        );
        self.has_imports = true;
        self.host_contexts.push(ctx);
    }

    fn instantiate(&self, wasm: &[u8]) -> Box<dyn ModuleInstance> {
        // SAFETY: `self.engine` is valid and `wasm` is a readable byte slice of length `wasm.len()`.
        let raw_mod = unsafe { ffi::wasmvm_module_compile(self.engine, wasm.as_ptr(), wasm.len()) };
        assert!(
            !raw_mod.is_null(),
            "taut-wasmvm: wasmvm_module_compile failed: {}",
            last_error_string()
        );
        let module = RawModule(raw_mod);

        // SAFETY: `module.0` and `self.linker` are valid handles.
        let instance = unsafe {
            if self.has_imports {
                ffi::wasmvm_instance_new_with_linker(module.0, self.linker)
            } else {
                ffi::wasmvm_instance_new(module.0)
            }
        };
        assert!(
            !instance.is_null(),
            "taut-wasmvm: instantiation failed: {}",
            last_error_string()
        );
        drop(module);

        Box::new(TautWasmVmModule {
            instance,
            func_cache: HashMap::new(),
            arg_kinds: Vec::new(),
            arg_bits: Vec::new(),
            out_kinds: Vec::new(),
            out_bits: Vec::new(),
            _host_contexts: self.host_contexts.clone(),
        })
    }
}

impl TautWasmVmModule {
    fn resolve_func(&mut self, name: &str) -> anyhow::Result<i32> {
        if let Some(&idx) = self.func_cache.get(name) {
            return Ok(idx);
        }
        let c_name = CString::new(name)
            .map_err(|_| anyhow!("taut-wasmvm: export name `{name}` contains NUL byte"))?;
        // SAFETY: `self.instance` is valid and `c_name` is NUL-terminated.
        let idx = unsafe { ffi::wasmvm_func_lookup(self.instance, c_name.as_ptr()) };
        if idx < 0 {
            bail!(
                "taut-wasmvm: failed to look up export `{name}` (status={idx}): {}",
                last_error_string()
            );
        }
        self.func_cache.insert(name.into(), idx);
        Ok(idx)
    }
}

impl ModuleInstance for TautWasmVmModule {
    fn call(
        &mut self,
        name: &str,
        params: &[utils::Val],
        results: &mut [utils::Val],
    ) -> anyhow::Result<()> {
        let func_idx = self.resolve_func(name)?;

        self.arg_kinds.clear();
        self.arg_bits.clear();
        self.arg_kinds.reserve(params.len());
        self.arg_bits.reserve(params.len());
        for &val in params {
            let (kind, bits) = val_to_cabi(val);
            self.arg_kinds.push(kind);
            self.arg_bits.push(bits);
        }

        let max_results = i32::try_from(results.len())
            .map_err(|_| anyhow!("taut-wasmvm: result buffer exceeds i32::MAX"))?;
        let argc = i32::try_from(params.len())
            .map_err(|_| anyhow!("taut-wasmvm: argument count exceeds i32::MAX"))?;

        self.out_kinds.resize(results.len(), 0);
        self.out_bits.resize(results.len(), 0);

        let (arg_kinds_ptr, arg_bits_ptr) = if params.is_empty() {
            (ptr::null(), ptr::null())
        } else {
            (self.arg_kinds.as_ptr(), self.arg_bits.as_ptr())
        };
        let (out_kinds_ptr, out_bits_ptr) = if results.is_empty() {
            (ptr::null_mut(), ptr::null_mut())
        } else {
            (self.out_kinds.as_mut_ptr(), self.out_bits.as_mut_ptr())
        };
        let mut out_nresults: i32 = 0;

        // SAFETY: `self.instance` is valid; all input/output buffers match `argc` and `max_results`.
        let status = unsafe {
            ffi::wasmvm_func_call_idx_vals(
                self.instance,
                func_idx,
                argc,
                arg_kinds_ptr,
                arg_bits_ptr,
                max_results,
                out_kinds_ptr,
                out_bits_ptr,
                &mut out_nresults,
            )
        };
        if status != ffi::WASMVM_OK {
            // SAFETY: Thread-local getter safe to call after any failed C-ABI call.
            let trap = unsafe { ffi::wasmvm_last_trap_code() };
            bail!(
                "taut-wasmvm: call to `{name}` failed (status={status}, trap={trap}): {}",
                last_error_string()
            );
        }

        let got = usize::try_from(out_nresults)
            .map_err(|_| anyhow!("taut-wasmvm: negative result count ({out_nresults})"))?;
        if got != results.len() {
            bail!(
                "taut-wasmvm: `{name}` returned {got} results but {} were expected",
                results.len()
            );
        }
        for i in 0..got {
            results[i] = cabi_to_val(self.out_kinds[i], self.out_bits[i])?;
        }
        Ok(())
    }

    fn read_memory(&mut self, name: &str, ptr: u32, buffer: &mut [u8]) -> anyhow::Result<()> {
        let c_name = CString::new(name)
            .map_err(|_| anyhow!("taut-wasmvm: memory name `{name}` contains NUL byte"))?;
        let dst = if buffer.is_empty() {
            ptr::null_mut()
        } else {
            buffer.as_mut_ptr()
        };
        // SAFETY: `self.instance` is valid and `dst` points to `buffer.len()` writable bytes.
        let status = unsafe {
            ffi::wasmvm_memory_read(self.instance, c_name.as_ptr(), ptr, dst, buffer.len())
        };
        if status != ffi::WASMVM_OK {
            bail!(
                "taut-wasmvm: read_memory(`{name}`, {ptr}, {}) failed (status={status}): {}",
                buffer.len(),
                last_error_string()
            );
        }
        Ok(())
    }

    fn write_memory(&mut self, name: &str, ptr: u32, buffer: &[u8]) -> anyhow::Result<()> {
        let c_name = CString::new(name)
            .map_err(|_| anyhow!("taut-wasmvm: memory name `{name}` contains NUL byte"))?;
        let src = if buffer.is_empty() {
            ptr::null()
        } else {
            buffer.as_ptr()
        };
        // SAFETY: `self.instance` is valid and `src` points to `buffer.len()` readable bytes.
        let status = unsafe {
            ffi::wasmvm_memory_write(self.instance, c_name.as_ptr(), ptr, src, buffer.len())
        };
        if status != ffi::WASMVM_OK {
            bail!(
                "taut-wasmvm: write_memory(`{name}`, {ptr}, {}) failed (status={status}): {}",
                buffer.len(),
                last_error_string()
            );
        }
        Ok(())
    }
}

/// C-ABI host callback trampoline bridging `wasmvm_host_func_t` to `benchmark_utils::HostFunc`.
///
/// Catches any Rust panic before crossing the `extern "C"` boundary and converts it into a clean
/// WebAssembly trap (`WASMVM_ERR_TRAP`).
unsafe extern "C" fn host_func_trampoline(
    user_data: *mut c_void,
    nparams: i32,
    param_bits: *const u64,
    nresults: i32,
    result_bits: *mut u64,
) -> i32 {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if user_data.is_null() || nparams < 0 || nresults < 0 {
            return ffi::WASMVM_ERR_TRAP;
        }
        // SAFETY: `user_data` was produced by `Arc::as_ptr` on a `HostFuncContext` kept alive by
        // both the owning linker and the live module instance.
        let ctx = unsafe { &*(user_data as *const HostFuncContext) };
        let np = nparams as usize;
        let nr = nresults as usize;
        if np != ctx.param_tys.len() || nr != ctx.result_tys.len() {
            return ffi::WASMVM_ERR_TRAP;
        }
        if (np > 0 && param_bits.is_null()) || (nr > 0 && result_bits.is_null()) {
            return ffi::WASMVM_ERR_TRAP;
        }

        const INLINE_CAP: usize = 16;
        let mut stack_in = [utils::Val::I32(0); INLINE_CAP];
        let mut heap_in = Vec::new();
        let in_slice: &mut [utils::Val] = if np <= INLINE_CAP {
            &mut stack_in[..np]
        } else {
            heap_in.resize(np, utils::Val::I32(0));
            &mut heap_in[..]
        };

        for (i, (&ty, slot)) in ctx.param_tys.iter().zip(in_slice.iter_mut()).enumerate() {
            // SAFETY: `param_bits` is non-null and valid for `np` `u64` entries.
            let bits = unsafe { *param_bits.add(i) };
            *slot = bits_to_val(ty, bits);
        }

        let mut stack_out = [utils::Val::I32(0); INLINE_CAP];
        let mut heap_out = Vec::new();
        let out_slice: &mut [utils::Val] = if nr <= INLINE_CAP {
            &mut stack_out[..nr]
        } else {
            heap_out.resize(nr, utils::Val::I32(0));
            &mut heap_out[..]
        };
        for (&ty, slot) in ctx.result_tys.iter().zip(out_slice.iter_mut()) {
            *slot = utils::Val::default_for_ty(ty);
        }

        (ctx.func)(in_slice, out_slice);

        for (i, (&expected_ty, &val)) in ctx.result_tys.iter().zip(out_slice.iter()).enumerate() {
            let (kind, bits) = val_to_cabi(val);
            if kind != val_type_to_kind(expected_ty) {
                return ffi::WASMVM_ERR_TRAP;
            }
            // SAFETY: `result_bits` is non-null and valid for `nr` writable `u64` entries.
            unsafe { *result_bits.add(i) = bits };
        }
        ffi::WASMVM_OK
    }));

    outcome.unwrap_or(ffi::WASMVM_ERR_TRAP)
}

fn last_error_string() -> String {
    // SAFETY: `wasmvm_last_error` returns a valid NUL-terminated thread-local C string (or NULL).
    let ptr = unsafe { ffi::wasmvm_last_error() };
    if ptr.is_null() {
        return String::from("(no error message)");
    }
    // SAFETY: `ptr` is non-null and NUL-terminated.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

#[inline]
fn val_type_to_kind(ty: utils::ValType) -> u8 {
    match ty {
        utils::ValType::I32 => ffi::WASMVM_VAL_I32,
        utils::ValType::I64 => ffi::WASMVM_VAL_I64,
        utils::ValType::F32 => ffi::WASMVM_VAL_F32,
        utils::ValType::F64 => ffi::WASMVM_VAL_F64,
    }
}

#[inline]
fn val_to_cabi(val: utils::Val) -> (u8, u64) {
    match val {
        utils::Val::I32(v) => (ffi::WASMVM_VAL_I32, (v as u32) as u64),
        utils::Val::I64(v) => (ffi::WASMVM_VAL_I64, v as u64),
        utils::Val::F32(v) => (ffi::WASMVM_VAL_F32, v.to_bits() as u64),
        utils::Val::F64(v) => (ffi::WASMVM_VAL_F64, v.to_bits()),
    }
}

#[inline]
fn bits_to_val(ty: utils::ValType, bits: u64) -> utils::Val {
    match ty {
        utils::ValType::I32 => utils::Val::I32((bits as u32) as i32),
        utils::ValType::I64 => utils::Val::I64(bits as i64),
        utils::ValType::F32 => utils::Val::F32(f32::from_bits(bits as u32)),
        utils::ValType::F64 => utils::Val::F64(f64::from_bits(bits)),
    }
}

#[inline]
fn cabi_to_val(kind: u8, bits: u64) -> anyhow::Result<utils::Val> {
    match kind {
        ffi::WASMVM_VAL_I32 => Ok(utils::Val::I32((bits as u32) as i32)),
        ffi::WASMVM_VAL_I64 => Ok(utils::Val::I64(bits as i64)),
        ffi::WASMVM_VAL_F32 => Ok(utils::Val::F32(f32::from_bits(bits as u32))),
        ffi::WASMVM_VAL_F64 => Ok(utils::Val::F64(f64::from_bits(bits))),
        other => bail!("taut-wasmvm: unsupported result kind tag {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Serialize C-ABI unit tests because `libwasmvm.a`'s handle slot table is single-threaded.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn all_tiers() -> Vec<i32> {
        vec![
            ffi::WASMVM_TIER_INTERPRETER,
            ffi::WASMVM_TIER_1,
            ffi::WASMVM_TIER_2,
        ]
    }

    #[test]
    fn call_all_scalar_types_and_multi_value() {
        let _guard = TEST_LOCK.lock().unwrap();
        let wasm = wat::parse_str(
            r#"
            (module
              (func (export "mix")
                (param $a i32) (param $b i64) (param $c f32) (param $d f64)
                (result i32 i64 f32 f64)
                (i32.add (local.get $a) (i32.const 10))
                (i64.add (local.get $b) (i64.const -5))
                (f32.add (local.get $c) (f32.const 0.5))
                (f64.mul (local.get $d) (f64.const 2.0))
              )
            )
            "#,
        )
        .unwrap();

        for tier in all_tiers() {
            let rt = TautWasmVmInstance::new(tier);
            let mut inst = rt.instantiate(&wasm);
            let params = [
                utils::Val::I32(-3),
                utils::Val::I64(100),
                utils::Val::F32(1.25),
                utils::Val::F64(-3.5),
            ];
            let mut results = [
                utils::Val::I32(0),
                utils::Val::I64(0),
                utils::Val::F32(0.0),
                utils::Val::F64(0.0),
            ];
            inst.call("mix", &params, &mut results)
                .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
            assert_eq!(results[0].unwrap_i32(), 7);
            assert_eq!(results[1].unwrap_i64(), 95);
            assert_eq!(results[2].unwrap_f32(), 1.75);
            assert_eq!(results[3].unwrap_f64(), -7.0);
        }
    }

    #[test]
    fn link_func_all_types_and_survives_runtime_drop() {
        let _guard = TEST_LOCK.lock().unwrap();
        let wasm = wat::parse_str(
            r#"
            (module
              (import "env" "combine" (func $combine (param i32 i64 f32 f64) (result i64 f64)))
              (func (export "run") (param i32 i64 f32 f64) (result i64 f64)
                (call $combine (local.get 0) (local.get 1) (local.get 2) (local.get 3))
              )
            )
            "#,
        )
        .unwrap();

        fn host_combine(params: &[utils::Val], results: &mut [utils::Val]) {
            let a = params[0].unwrap_i32() as i64;
            let b = params[1].unwrap_i64();
            let c = params[2].unwrap_f32() as f64;
            let d = params[3].unwrap_f64();
            results[0] = utils::Val::I64(a + b);
            results[1] = utils::Val::F64(c + d);
        }

        for tier in all_tiers() {
            let mut inst = {
                let mut rt = TautWasmVmInstance::new(tier);
                rt.link_func(
                    "env",
                    "combine",
                    utils::FuncType::new(
                        [
                            utils::ValType::I32,
                            utils::ValType::I64,
                            utils::ValType::F32,
                            utils::ValType::F64,
                        ],
                        [utils::ValType::I64, utils::ValType::F64],
                    ),
                    host_combine,
                );
                rt.instantiate(&wasm)
                // `rt` (engine + linker) intentionally drops here while `inst` remains live!
            };

            let params = [
                utils::Val::I32(-10),
                utils::Val::I64(52),
                utils::Val::F32(1.5),
                utils::Val::F64(2.25),
            ];
            let mut results = [utils::Val::I64(0), utils::Val::F64(0.0)];
            inst.call("run", &params, &mut results)
                .unwrap_or_else(|e| panic!("tier {tier}: {e}"));
            assert_eq!(results[0].unwrap_i64(), 42);
            assert_eq!(results[1].unwrap_f64(), 3.75);
        }
    }

    #[test]
    fn memory_read_write_and_oob_rejected() {
        let _guard = TEST_LOCK.lock().unwrap();
        let wasm = wat::parse_str(
            r#"
            (module
              (memory (export "memory") 1)
              (func (export "inc_u32") (param $off i32) (result i32)
                (local $v i32)
                (local.set $v (i32.add (i32.load (local.get $off)) (i32.const 1)))
                (i32.store (local.get $off) (local.get $v))
                (local.get $v)
              )
            )
            "#,
        )
        .unwrap();

        for tier in all_tiers() {
            let rt = TautWasmVmInstance::new(tier);
            let mut inst = rt.instantiate(&wasm);

            let input = 1337u32.to_le_bytes();
            inst.write_memory("memory", 128, &input).unwrap();

            let mut out = [utils::Val::I32(0)];
            inst.call("inc_u32", &[utils::Val::I32(128)], &mut out)
                .unwrap();
            assert_eq!(out[0].unwrap_i32(), 1338);

            let mut read_back = [0u8; 4];
            inst.read_memory("memory", 128, &mut read_back).unwrap();
            assert_eq!(u32::from_le_bytes(read_back), 1338);

            // Out-of-bounds and wraparound offsets must fail closed.
            assert!(inst.read_memory("memory", 65536, &mut read_back).is_err());
            assert!(
                inst.read_memory("memory", u32::MAX, &mut read_back)
                    .is_err()
            );
            assert!(inst.write_memory("memory", 65535, &input).is_err());
            assert!(inst.read_memory("nonexistent", 0, &mut read_back).is_err());
        }
    }

    #[test]
    fn host_panic_is_caught_as_trap() {
        let _guard = TEST_LOCK.lock().unwrap();
        let wasm = wat::parse_str(
            r#"
            (module
              (import "env" "boom" (func $boom))
              (func (export "run") (call $boom))
            )
            "#,
        )
        .unwrap();

        fn host_boom(_params: &[utils::Val], _results: &mut [utils::Val]) {
            panic!("intentional host panic");
        }

        for tier in all_tiers() {
            let mut rt = TautWasmVmInstance::new(tier);
            rt.link_func("env", "boom", utils::FuncType::new([], []), host_boom);
            let mut inst = rt.instantiate(&wasm);
            let err = inst
                .call("run", &[], &mut [])
                .expect_err("panicking host func must trap");
            assert!(
                err.to_string().contains("status=-6") || err.to_string().contains("trap"),
                "tier {tier}: unexpected error: {err}"
            );
        }
    }

    #[test]
    fn runtime_trait_ids_and_roundtrip() {
        let _guard = TEST_LOCK.lock().unwrap();
        let wasm = wat::parse_str(
            r#"
            (module
              (func (export "add") (param i32 i32) (result i32)
                (i32.add (local.get 0) (local.get 1))
              )
            )
            "#,
        )
        .unwrap();

        let mut runtimes: Vec<TautWasmVm> = Vec::new();
        #[cfg(feature = "jit")]
        runtimes.push(TautWasmVm { tier: Tier::Jit });
        #[cfg(feature = "interp")]
        runtimes.push(TautWasmVm { tier: Tier::Interp });

        for vm in runtimes {
            let expected_id = match vm.tier {
                #[cfg(feature = "jit")]
                Tier::Jit => "taut-wasmvm.jit",
                #[cfg(feature = "interp")]
                Tier::Interp => "taut-wasmvm.interpreter",
            };
            assert_eq!(vm.id(), expected_id);
            let rt = vm
                .setup(TestId::Execute(utils::ExecuteTestId::CounterLocal))
                .expect("setup must return Some");
            let mut inst = rt.instantiate(&wasm);
            let mut out = [utils::Val::I32(0)];
            inst.call("add", &[utils::Val::I32(19), utils::Val::I32(23)], &mut out)
                .unwrap();
            assert_eq!(out[0].unwrap_i32(), 42);
        }
    }

    #[test]
    fn engine_tier_and_negative_or_dirty_cabi_args() {
        let _guard = TEST_LOCK.lock().unwrap();
        init_runtime_once();

        // 1. Verify `wasmvm_engine_tier` across all 4 tiers plus invalid/freed handles.
        assert_eq!(
            unsafe { ffi::wasmvm_engine_tier(ptr::null_mut()) },
            ffi::WASMVM_ERR_INVALID_HANDLE
        );
        for expected_tier in [
            ffi::WASMVM_TIER_INTERPRETER,
            ffi::WASMVM_TIER_AUTO,
            ffi::WASMVM_TIER_1,
            ffi::WASMVM_TIER_2,
        ] {
            let eng = unsafe { ffi::wasmvm_engine_new(expected_tier) };
            assert!(
                !eng.is_null(),
                "tier {expected_tier} engine creation failed"
            );
            assert_eq!(unsafe { ffi::wasmvm_engine_tier(eng) }, expected_tier);
            unsafe { ffi::wasmvm_engine_free(eng) };
            assert_eq!(
                unsafe { ffi::wasmvm_engine_tier(eng) },
                ffi::WASMVM_ERR_INVALID_HANDLE
            );
        }

        // 2. Verify negative `int32_t` arguments fail closed with `WASMVM_ERR_INVALID_ARG`
        //    and dirty upper-32-bit `uint32_t` memory offsets are masked cleanly.
        let wasm = wat::parse_str(
            r#"
            (module
              (memory (export "memory") 1)
              (func (export "id") (param i32) (result i32) (local.get 0))
            )
            "#,
        )
        .unwrap();

        let rt = TautWasmVmInstance::new(ffi::WASMVM_TIER_INTERPRETER);
        assert_eq!(
            unsafe { ffi::wasmvm_engine_tier(rt.engine) },
            ffi::WASMVM_TIER_INTERPRETER
        );

        let mod_name = CString::new("env").unwrap();
        let fn_name = CString::new("bad").unwrap();
        assert_eq!(
            unsafe {
                ffi::wasmvm_linker_define_func(
                    rt.linker,
                    mod_name.as_ptr(),
                    fn_name.as_ptr(),
                    -1,
                    ptr::null(),
                    0,
                    ptr::null(),
                    host_func_trampoline,
                    ptr::null_mut(),
                )
            },
            ffi::WASMVM_ERR_INVALID_ARG
        );
        assert_eq!(
            unsafe {
                ffi::wasmvm_linker_define_func(
                    rt.linker,
                    mod_name.as_ptr(),
                    fn_name.as_ptr(),
                    0,
                    ptr::null(),
                    -1,
                    ptr::null(),
                    host_func_trampoline,
                    ptr::null_mut(),
                )
            },
            ffi::WASMVM_ERR_INVALID_ARG
        );

        let raw_mod = unsafe { ffi::wasmvm_module_compile(rt.engine, wasm.as_ptr(), wasm.len()) };
        assert!(!raw_mod.is_null());
        let module = RawModule(raw_mod);
        let raw_inst = unsafe { ffi::wasmvm_instance_new(module.0) };
        assert!(!raw_inst.is_null());

        let ak = [ffi::WASMVM_VAL_I32];
        let ab = [7u64];
        let mut ok = [0u8];
        let mut ob = [0u64];
        let mut nres = 0i32;

        assert_eq!(
            unsafe {
                ffi::wasmvm_func_call_idx_vals(
                    raw_inst,
                    -1,
                    1,
                    ak.as_ptr(),
                    ab.as_ptr(),
                    1,
                    ok.as_mut_ptr(),
                    ob.as_mut_ptr(),
                    &mut nres,
                )
            },
            ffi::WASMVM_ERR_INVALID_ARG
        );
        assert_eq!(
            unsafe {
                ffi::wasmvm_func_call_idx_vals(
                    raw_inst,
                    0,
                    -1,
                    ptr::null(),
                    ptr::null(),
                    1,
                    ok.as_mut_ptr(),
                    ob.as_mut_ptr(),
                    &mut nres,
                )
            },
            ffi::WASMVM_ERR_INVALID_ARG
        );
        assert_eq!(
            unsafe {
                ffi::wasmvm_func_call_idx_vals(
                    raw_inst,
                    0,
                    1,
                    ak.as_ptr(),
                    ab.as_ptr(),
                    -1,
                    ok.as_mut_ptr(),
                    ob.as_mut_ptr(),
                    &mut nres,
                )
            },
            ffi::WASMVM_ERR_INVALID_ARG
        );

        // Pass dirty upper 32 bits (`0xDEAD_BEEF << 32 | 128`) in the `uint32_t offset` register.
        let mem_name = CString::new("memory").unwrap();
        let payload = [0xAAu8, 0xBB, 0xCC, 0xDD];
        let mut read_back = [0u8; 4];
        let dirty_off: u64 = (0xDEAD_BEEFu64 << 32) | 128u64;
        type RawMemWriteDirty = unsafe extern "C" fn(
            *mut ffi::WasmvmInstance,
            *const std::ffi::c_char,
            u64,
            *const u8,
            usize,
        ) -> i32;
        type RawMemReadDirty = unsafe extern "C" fn(
            *mut ffi::WasmvmInstance,
            *const std::ffi::c_char,
            u64,
            *mut u8,
            usize,
        ) -> i32;
        let write_dirty: RawMemWriteDirty = unsafe {
            std::mem::transmute::<
                unsafe extern "C" fn(
                    *mut ffi::WasmvmInstance,
                    *const std::ffi::c_char,
                    u32,
                    *const u8,
                    usize,
                ) -> i32,
                RawMemWriteDirty,
            >(ffi::wasmvm_memory_write)
        };
        let read_dirty: RawMemReadDirty = unsafe {
            std::mem::transmute::<
                unsafe extern "C" fn(
                    *mut ffi::WasmvmInstance,
                    *const std::ffi::c_char,
                    u32,
                    *mut u8,
                    usize,
                ) -> i32,
                RawMemReadDirty,
            >(ffi::wasmvm_memory_read)
        };
        assert_eq!(
            unsafe {
                write_dirty(
                    raw_inst,
                    mem_name.as_ptr(),
                    dirty_off,
                    payload.as_ptr(),
                    payload.len(),
                )
            },
            ffi::WASMVM_OK
        );
        assert_eq!(
            unsafe {
                read_dirty(
                    raw_inst,
                    mem_name.as_ptr(),
                    dirty_off,
                    read_back.as_mut_ptr(),
                    read_back.len(),
                )
            },
            ffi::WASMVM_OK
        );
        assert_eq!(read_back, payload);

        unsafe { ffi::wasmvm_instance_free(raw_inst) };
    }
}
