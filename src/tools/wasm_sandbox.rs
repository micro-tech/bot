//! Wasmi-based Wasm tool sandbox prototype.
//!
//! The documented target architecture from `docs/sandbox-design.md`
//! (task 368): capability-based isolation with no ambient authority,
//! where the process sandbox can only bound a same-UID child. This
//! module is the first step — a host that runs one precompiled `.wasm`
//! tool module per call under hard limits. It is NOT wired into tool
//! dispatch, skill evaluation, or self-deployment; nothing here lets a
//! guest reach Helix tools, files, network, or environment.
//!
//! Build with `--features wasm-sandbox`. Without the feature the types
//! still compile and [`run_wasm_tool`] returns
//! [`WasmSandboxError::FeatureDisabled`], so callers can be written
//! against one API and the default build carries no Wasm runtime.
//!
//! # Guest ABI (JSON in / JSON out)
//!
//! A guest module must export exactly this surface:
//!
//! - `memory`: its linear memory (one memory; multi-memory and
//!   memory64 are disabled in the engine config).
//! - `alloc(len: i32) -> i32`: returns a pointer to `len` writable
//!   bytes in `memory` for the host to write the input into. Returning
//!   a pointer whose range leaves linear memory is an ABI violation.
//! - `run(ptr: i32, len: i32) -> i64`: reads `len` bytes of UTF-8
//!   JSON at `ptr`, computes, and returns a packed
//!   `(out_ptr << 32) | out_len` pointing at UTF-8 JSON output in
//!   `memory`. The host bounds-checks and size-caps that range before
//!   reading it, then parses it as JSON.
//!
//! # What the host enforces
//!
//! - **No imports, by default and by construction.** Any import at all
//!   (function, memory, table, global — WASI included) is rejected
//!   before instantiation with [`WasmSandboxError::ImportDenied`], and
//!   the linker is empty, so there is no host function a guest could
//!   call even if the pre-check were bypassed. A future allowlist
//!   (e.g. a log sink) must be added deliberately, per import.
//! - **Fuel.** Wasmi fuel metering is on and one budget covers
//!   instantiation, `alloc`, and `run`. Exhaustion traps and is
//!   reported as [`WasmSandboxError::OutOfFuel`], never a hang.
//! - **Memory.** A `StoreLimits` limiter caps linear memory at
//!   `max_memory_bytes` (initial allocation and `memory.grow` alike;
//!   grow past the cap returns -1 to the guest, per spec), plus one
//!   instance, one memory, and a bounded table.
//! - **Size caps.** Module, input, and output byte caps are checked
//!   host-side before any guest code runs / before output is read.
//! - **No start function.** Modules with a `start` section are
//!   rejected; guest code runs only when the host calls `alloc`/`run`.
//! - **Fresh store per call.** No state survives between calls.
//!
//! # Honest limits
//!
//! - Fuel bounds guest instructions, not wall-clock: host-side module
//!   validation/compilation time is bounded only by the module size
//!   cap. A wall-clock deadline (epoch interruption or a worker
//!   thread) is future work if modules get large.
//! - This runs in-process. Wasmi is memory-safe Rust, but a runtime
//!   bug is a host bug; the process sandbox remains the outer layer
//!   for anything that also needs OS access.
//! - Guests are precompiled `.wasm` binaries. Compiling skill source
//!   to `wasm32` is the separate pipeline task 368 already flagged.

use serde_json::Value;
use std::fmt;

/// Default fuel budget for one call (instantiation + alloc + run).
/// Roughly: a small pure-computation tool needs far less; an infinite
/// loop dies quickly instead of spinning a Helix thread.
pub const DEFAULT_FUEL: u64 = 10_000_000;
/// Default linear-memory cap: 16 MiB.
pub const DEFAULT_MAX_MEMORY_BYTES: usize = 16 * 1024 * 1024;
/// Default module size cap: 4 MiB of `.wasm` binary.
pub const DEFAULT_MAX_MODULE_BYTES: usize = 4 * 1024 * 1024;
/// Default JSON input cap: 64 KiB.
pub const DEFAULT_MAX_INPUT_BYTES: usize = 64 * 1024;
/// Default JSON output cap: 64 KiB.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Table element cap handed to the store limiter. One table is
/// allowed (a compiled guest may carry an indirect-call table), but
/// it cannot grow without bound.
#[cfg(feature = "wasm-sandbox")]
const MAX_TABLE_ELEMENTS: usize = 10_000;

/// Limits for one sandboxed call. Defaults are the constants above;
/// callers tighten per tool, never loosen past what the tool needs.
#[derive(Debug, Clone)]
pub struct WasmSandboxConfig {
    /// Total Wasmi fuel for instantiation + `alloc` + `run`.
    pub fuel: u64,
    /// Linear-memory ceiling in bytes (initial + grow).
    pub max_memory_bytes: usize,
    /// Largest accepted `.wasm` binary, in bytes.
    pub max_module_bytes: usize,
    /// Largest serialized JSON input, in bytes.
    pub max_input_bytes: usize,
    /// Largest accepted JSON output, in bytes.
    pub max_output_bytes: usize,
}

impl Default for WasmSandboxConfig {
    fn default() -> Self {
        Self {
            fuel: DEFAULT_FUEL,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_module_bytes: DEFAULT_MAX_MODULE_BYTES,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

/// A successful sandboxed call.
#[derive(Debug, Clone)]
pub struct WasmToolOutcome {
    /// The guest output, parsed as JSON.
    pub output: Value,
    /// Fuel consumed by instantiation + `alloc` + `run`.
    pub fuel_consumed: u64,
    /// Fuel left unspent from the configured budget.
    pub fuel_remaining: u64,
}

/// Why a sandboxed call did not produce output. Every variant is a
/// host-side verdict; guest traps never propagate as panics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmSandboxError {
    /// Built without `--features wasm-sandbox`.
    FeatureDisabled,
    /// A config value cannot work (zero fuel / zero caps).
    InvalidConfig(String),
    /// Module binary over `max_module_bytes`.
    ModuleTooLarge { size: usize, max: usize },
    /// Serialized JSON input over `max_input_bytes`.
    InputTooLarge { size: usize, max: usize },
    /// Guest declared an output over `max_output_bytes`.
    OutputTooLarge { size: usize, max: usize },
    /// Bytes are not a valid Wasm module (or use a disabled feature,
    /// e.g. a `start` section or multi-memory).
    InvalidModule(String),
    /// The guest imports something. Deny-by-default: no import is
    /// satisfied, whatever the module or name.
    ImportDenied { module: String, name: String },
    /// Instantiation failed (e.g. initial memory over the cap).
    InstantiationFailed(String),
    /// A required export (`memory` / `alloc` / `run`) is missing or
    /// has the wrong type.
    MissingOrInvalidExport { name: String, detail: String },
    /// The fuel budget ran out during instantiation, `alloc`, or `run`.
    OutOfFuel { stage: &'static str },
    /// The guest trapped (unreachable, out-of-bounds access, ...).
    Trap { stage: &'static str, detail: String },
    /// The guest broke the ABI (pointer/length outside linear memory).
    AbiViolation(String),
    /// Guest output was not valid UTF-8 JSON.
    InvalidOutput(String),
}

impl fmt::Display for WasmSandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FeatureDisabled => {
                write!(f, "wasm sandbox not built (enable --features wasm-sandbox)")
            }
            Self::InvalidConfig(msg) => write!(f, "invalid wasm sandbox config: {msg}"),
            Self::ModuleTooLarge { size, max } => {
                write!(f, "wasm module too large: {size} bytes (max {max})")
            }
            Self::InputTooLarge { size, max } => {
                write!(f, "wasm tool input too large: {size} bytes (max {max})")
            }
            Self::OutputTooLarge { size, max } => {
                write!(f, "wasm tool output too large: {size} bytes (max {max})")
            }
            Self::InvalidModule(msg) => write!(f, "invalid wasm module: {msg}"),
            Self::ImportDenied { module, name } => {
                write!(
                    f,
                    "wasm import denied (no imports allowed): {module}.{name}"
                )
            }
            Self::InstantiationFailed(msg) => write!(f, "wasm instantiation failed: {msg}"),
            Self::MissingOrInvalidExport { name, detail } => {
                write!(f, "wasm export {name} missing or invalid: {detail}")
            }
            Self::OutOfFuel { stage } => write!(f, "wasm tool out of fuel during {stage}"),
            Self::Trap { stage, detail } => write!(f, "wasm tool trapped during {stage}: {detail}"),
            Self::AbiViolation(msg) => write!(f, "wasm tool ABI violation: {msg}"),
            Self::InvalidOutput(msg) => write!(f, "wasm tool output is not valid JSON: {msg}"),
        }
    }
}

impl std::error::Error for WasmSandboxError {}

fn validate_config(config: &WasmSandboxConfig) -> Result<(), WasmSandboxError> {
    if config.fuel == 0 {
        return Err(WasmSandboxError::InvalidConfig(
            "fuel must be greater than zero".to_string(),
        ));
    }
    for (name, value) in [
        ("max_memory_bytes", config.max_memory_bytes),
        ("max_module_bytes", config.max_module_bytes),
        ("max_input_bytes", config.max_input_bytes),
        ("max_output_bytes", config.max_output_bytes),
    ] {
        if value == 0 {
            return Err(WasmSandboxError::InvalidConfig(format!(
                "{name} must be greater than zero"
            )));
        }
    }
    Ok(())
}

/// Run one Wasm tool module against JSON `input` under `config`.
///
/// See the module docs for the guest ABI and the enforced limits.
/// Each call is a fresh engine/store/instance: no guest state, and no
/// host capability, crosses the boundary in either direction except
/// the JSON bytes.
#[cfg(feature = "wasm-sandbox")]
pub fn run_wasm_tool(
    module_bytes: &[u8],
    input: &Value,
    config: &WasmSandboxConfig,
) -> Result<WasmToolOutcome, WasmSandboxError> {
    use wasmi::{Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder, TrapCode};

    validate_config(config)?;
    if module_bytes.len() > config.max_module_bytes {
        return Err(WasmSandboxError::ModuleTooLarge {
            size: module_bytes.len(),
            max: config.max_module_bytes,
        });
    }
    let input_bytes = serde_json::to_vec(input)
        .map_err(|e| WasmSandboxError::InvalidOutput(format!("input not serializable: {e}")))?;
    if input_bytes.len() > config.max_input_bytes {
        return Err(WasmSandboxError::InputTooLarge {
            size: input_bytes.len(),
            max: config.max_input_bytes,
        });
    }
    let input_len =
        i32::try_from(input_bytes.len()).map_err(|_| WasmSandboxError::InputTooLarge {
            size: input_bytes.len(),
            max: config.max_input_bytes,
        })?;

    let mut engine_config = Config::default();
    engine_config.consume_fuel(true);
    // Guest code runs only via alloc/run, never at instantiation.
    engine_config.allow_start_fn(false);
    // The ABI is one i32-addressed memory.
    engine_config.wasm_multi_memory(false);
    let engine = Engine::new(&engine_config);

    let module = Module::new(&engine, module_bytes)
        .map_err(|e| WasmSandboxError::InvalidModule(e.to_string()))?;

    // Deny imports by default: reject before instantiation, naming the
    // first import, instead of letting the linker fail opaquely. The
    // linker below stays empty as the second layer.
    if let Some(import) = module.imports().next() {
        return Err(WasmSandboxError::ImportDenied {
            module: import.module().to_string(),
            name: import.name().to_string(),
        });
    }

    let limits = StoreLimitsBuilder::new()
        .memory_size(config.max_memory_bytes)
        .instances(1)
        .memories(1)
        .tables(1)
        .table_elements(MAX_TABLE_ELEMENTS)
        .build();
    let mut store = Store::new(&engine, limits);
    store.limiter(|limits: &mut StoreLimits| limits);
    store
        .set_fuel(config.fuel)
        .map_err(|e| WasmSandboxError::InvalidConfig(e.to_string()))?;

    let map_call_error = |stage: &'static str, e: wasmi::Error| {
        if e.as_trap_code() == Some(TrapCode::OutOfFuel) {
            WasmSandboxError::OutOfFuel { stage }
        } else {
            WasmSandboxError::Trap {
                stage,
                detail: e.to_string(),
            }
        }
    };

    let linker = Linker::<StoreLimits>::new(&engine);
    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .map_err(|e| {
            if e.as_trap_code() == Some(TrapCode::OutOfFuel) {
                WasmSandboxError::OutOfFuel {
                    stage: "instantiation",
                }
            } else {
                WasmSandboxError::InstantiationFailed(e.to_string())
            }
        })?;

    let memory = instance.get_memory(&store, "memory").ok_or_else(|| {
        WasmSandboxError::MissingOrInvalidExport {
            name: "memory".to_string(),
            detail: "no exported linear memory named memory".to_string(),
        }
    })?;
    let alloc = instance
        .get_typed_func::<i32, i32>(&store, "alloc")
        .map_err(|e| WasmSandboxError::MissingOrInvalidExport {
            name: "alloc".to_string(),
            detail: e.to_string(),
        })?;
    let run = instance
        .get_typed_func::<(i32, i32), i64>(&store, "run")
        .map_err(|e| WasmSandboxError::MissingOrInvalidExport {
            name: "run".to_string(),
            detail: e.to_string(),
        })?;

    let input_ptr = alloc
        .call(&mut store, input_len)
        .map_err(|e| map_call_error("alloc", e))?;
    check_range(
        "alloc result",
        input_ptr,
        input_bytes.len(),
        memory.data_size(&store),
    )?;
    memory
        .write(&mut store, input_ptr as usize, &input_bytes)
        .map_err(|e| WasmSandboxError::AbiViolation(format!("cannot write input: {e}")))?;

    let packed = run
        .call(&mut store, (input_ptr, input_len))
        .map_err(|e| map_call_error("run", e))?;
    let out_ptr = (packed >> 32) as u32 as i32;
    let out_len = packed as u32 as usize;
    if out_len > config.max_output_bytes {
        return Err(WasmSandboxError::OutputTooLarge {
            size: out_len,
            max: config.max_output_bytes,
        });
    }
    check_range("run result", out_ptr, out_len, memory.data_size(&store))?;
    let mut out_bytes = vec![0u8; out_len];
    memory
        .read(&store, out_ptr as usize, &mut out_bytes)
        .map_err(|e| WasmSandboxError::AbiViolation(format!("cannot read output: {e}")))?;
    let output: Value = serde_json::from_slice(&out_bytes)
        .map_err(|e| WasmSandboxError::InvalidOutput(e.to_string()))?;

    let fuel_remaining = store.get_fuel().unwrap_or(0);
    Ok(WasmToolOutcome {
        output,
        fuel_consumed: config.fuel.saturating_sub(fuel_remaining),
        fuel_remaining,
    })
}

/// Feature-disabled stub: same signature, always refuses. Callers get
/// one API; the default build links no Wasm runtime.
#[cfg(not(feature = "wasm-sandbox"))]
pub fn run_wasm_tool(
    _module_bytes: &[u8],
    _input: &Value,
    config: &WasmSandboxConfig,
) -> Result<WasmToolOutcome, WasmSandboxError> {
    validate_config(config)?;
    Err(WasmSandboxError::FeatureDisabled)
}

/// Bounds-check a guest-supplied `(ptr, len)` range against the actual
/// linear-memory size. Negative pointers (the i32 view of a high u32)
/// and ranges that wrap or leave memory are ABI violations.
#[cfg(feature = "wasm-sandbox")]
fn check_range(
    what: &str,
    ptr: i32,
    len: usize,
    memory_size: usize,
) -> Result<(), WasmSandboxError> {
    let start = usize::try_from(ptr)
        .map_err(|_| WasmSandboxError::AbiViolation(format!("{what} pointer {ptr} is negative")))?;
    let end = start.checked_add(len).ok_or_else(|| {
        WasmSandboxError::AbiViolation(format!("{what} range {start}+{len} overflows"))
    })?;
    if end > memory_size {
        return Err(WasmSandboxError::AbiViolation(format!(
            "{what} range {start}..{end} leaves linear memory ({memory_size} bytes)"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_config_is_conservative() {
        let config = WasmSandboxConfig::default();
        assert_eq!(config.fuel, DEFAULT_FUEL);
        assert_eq!(config.max_memory_bytes, 16 * 1024 * 1024);
        assert!(validate_config(&config).is_ok());
        let zero_fuel = WasmSandboxConfig {
            fuel: 0,
            ..WasmSandboxConfig::default()
        };
        assert!(matches!(
            validate_config(&zero_fuel),
            Err(WasmSandboxError::InvalidConfig(_))
        ));
    }

    #[cfg(not(feature = "wasm-sandbox"))]
    #[test]
    fn feature_disabled_stub_refuses() {
        let err = run_wasm_tool(&[], &json!({}), &WasmSandboxConfig::default()).unwrap_err();
        assert_eq!(err, WasmSandboxError::FeatureDisabled);
    }

    #[cfg(feature = "wasm-sandbox")]
    mod guest {
        use super::*;

        fn compile(wat_text: &str) -> Vec<u8> {
            wat::parse_str(wat_text).expect("test guest WAT must compile")
        }

        /// Bump-allocator `alloc` shared by the fixtures: hands out
        /// memory from offset 1024 upward, never frees (one call).
        const ALLOC: &str = r#"
            (global $next (mut i32) (i32.const 1024))
            (func (export "alloc") (param $len i32) (result i32)
                (local $ptr i32)
                (local.set $ptr (global.get $next))
                (global.set $next
                    (i32.add (global.get $next) (local.get $len)))
                (local.get $ptr))
        "#;

        /// Computation guest: sums the ASCII digit bytes in the JSON
        /// input and answers {"sum":N} (single digit; fixtures keep
        /// the sum under 10). Proves JSON bytes in, real guest
        /// computation, JSON bytes out through the packed-pointer ABI.
        fn digit_sum_guest() -> Vec<u8> {
            compile(&format!(
                r#"(module
                    (memory (export "memory") 1)
                    {ALLOC}
                    (func (export "run") (param $ptr i32) (param $len i32) (result i64)
                        (local $i i32) (local $sum i32) (local $byte i32)
                        (block $done
                            (loop $scan
                                (br_if $done
                                    (i32.ge_u (local.get $i) (local.get $len)))
                                (local.set $byte
                                    (i32.load8_u
                                        (i32.add (local.get $ptr) (local.get $i))))
                                (if (i32.and
                                        (i32.ge_u (local.get $byte) (i32.const 48))
                                        (i32.le_u (local.get $byte) (i32.const 57)))
                                    (then (local.set $sum
                                        (i32.add (local.get $sum)
                                            (i32.sub (local.get $byte) (i32.const 48))))))
                                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                                (br $scan)))
                        ;; write {{"sum":N}} at 2048
                        (i32.store8 (i32.const 2048) (i32.const 123))
                        (i32.store8 (i32.const 2049) (i32.const 34))
                        (i32.store8 (i32.const 2050) (i32.const 115))
                        (i32.store8 (i32.const 2051) (i32.const 117))
                        (i32.store8 (i32.const 2052) (i32.const 109))
                        (i32.store8 (i32.const 2053) (i32.const 34))
                        (i32.store8 (i32.const 2054) (i32.const 58))
                        (i32.store8 (i32.const 2055)
                            (i32.add (i32.const 48) (local.get $sum)))
                        (i32.store8 (i32.const 2056) (i32.const 125))
                        (i64.or
                            (i64.shl (i64.const 2048) (i64.const 32))
                            (i64.const 9))))
                "#
            ))
        }

        #[test]
        fn computation_json_in_json_out() {
            let outcome = run_wasm_tool(
                &digit_sum_guest(),
                &json!({"a": 2, "b": 3}),
                &WasmSandboxConfig::default(),
            )
            .expect("digit-sum guest must run");
            assert_eq!(outcome.output, json!({"sum": 5}));
            assert!(outcome.fuel_consumed > 0);
            assert!(outcome.fuel_remaining < DEFAULT_FUEL);
        }

        #[test]
        fn imports_are_denied_by_default() {
            // Even a harmless-looking host function import is refused:
            // the allowlist is empty until one is added deliberately.
            let guest = compile(&format!(
                r#"(module
                    (import "env" "host_log" (func $host_log (param i32)))
                    (memory (export "memory") 1)
                    {ALLOC}
                    (func (export "run") (param i32 i32) (result i64)
                        (call $host_log (i32.const 0))
                        (i64.const 0)))
                "#
            ));
            let err = run_wasm_tool(&guest, &json!({}), &WasmSandboxConfig::default()).unwrap_err();
            assert_eq!(
                err,
                WasmSandboxError::ImportDenied {
                    module: "env".to_string(),
                    name: "host_log".to_string(),
                }
            );
        }

        #[test]
        fn fuel_exhaustion_traps_instead_of_hanging() {
            let guest = compile(&format!(
                r#"(module
                    (memory (export "memory") 1)
                    {ALLOC}
                    (func (export "run") (param i32 i32) (result i64)
                        (loop $spin (br $spin))
                        (i64.const 0)))
                "#
            ));
            let config = WasmSandboxConfig {
                fuel: 100_000,
                ..WasmSandboxConfig::default()
            };
            let err = run_wasm_tool(&guest, &json!({}), &config).unwrap_err();
            assert_eq!(err, WasmSandboxError::OutOfFuel { stage: "run" });
        }

        #[test]
        fn memory_grow_past_the_cap_is_denied() {
            // Guest asks for 100 more pages and reports whether the
            // grow failed. With a one-page cap it must fail (-1), and
            // the guest still answers cleanly with JSON.
            let guest = compile(&format!(
                r#"(module
                    (memory (export "memory") 1)
                    {ALLOC}
                    (data (i32.const 3000) "{{\"oom\":true}}")
                    (data (i32.const 3100) "{{\"oom\":false}}")
                    (func (export "run") (param i32 i32) (result i64)
                        (if (result i64)
                            (i32.eq (memory.grow (i32.const 100)) (i32.const -1))
                            (then (i64.or
                                (i64.shl (i64.const 3000) (i64.const 32))
                                (i64.const 12)))
                            (else (i64.or
                                (i64.shl (i64.const 3100) (i64.const 32))
                                (i64.const 13))))))
                "#
            ));
            let capped = WasmSandboxConfig {
                max_memory_bytes: 64 * 1024,
                ..WasmSandboxConfig::default()
            };
            let outcome = run_wasm_tool(&guest, &json!({}), &capped)
                .expect("grow-denied guest must still answer");
            assert_eq!(outcome.output, json!({"oom": true}));

            // Same guest, roomy cap: the grow succeeds, proving the
            // cap (not the guest) caused the denial above.
            let outcome = run_wasm_tool(&guest, &json!({}), &WasmSandboxConfig::default())
                .expect("roomy-cap guest must run");
            assert_eq!(outcome.output, json!({"oom": false}));
        }

        #[test]
        fn initial_memory_over_the_cap_fails_instantiation() {
            let guest = compile(&format!(
                r#"(module
                    (memory (export "memory") 4)
                    {ALLOC}
                    (func (export "run") (param i32 i32) (result i64)
                        (i64.const 0)))
                "#
            ));
            let capped = WasmSandboxConfig {
                max_memory_bytes: 64 * 1024,
                ..WasmSandboxConfig::default()
            };
            let err = run_wasm_tool(&guest, &json!({}), &capped).unwrap_err();
            assert!(
                matches!(err, WasmSandboxError::InstantiationFailed(_)),
                "expected instantiation failure, got {err:?}"
            );
        }

        #[test]
        fn invalid_module_and_missing_exports_are_rejected() {
            let err = run_wasm_tool(
                b"not wasm at all",
                &json!({}),
                &WasmSandboxConfig::default(),
            )
            .unwrap_err();
            assert!(matches!(err, WasmSandboxError::InvalidModule(_)));

            let no_run = compile(
                r#"(module
                    (memory (export "memory") 1)
                    (func (export "alloc") (param i32) (result i32)
                        (i32.const 1024)))
                "#,
            );
            let err =
                run_wasm_tool(&no_run, &json!({}), &WasmSandboxConfig::default()).unwrap_err();
            assert!(matches!(
                err,
                WasmSandboxError::MissingOrInvalidExport { ref name, .. } if name == "run"
            ));
        }

        #[test]
        fn size_caps_are_checked_host_side() {
            let guest = digit_sum_guest();
            let tiny_module = WasmSandboxConfig {
                max_module_bytes: 8,
                ..WasmSandboxConfig::default()
            };
            assert!(matches!(
                run_wasm_tool(&guest, &json!({}), &tiny_module),
                Err(WasmSandboxError::ModuleTooLarge { .. })
            ));

            let tiny_input = WasmSandboxConfig {
                max_input_bytes: 4,
                ..WasmSandboxConfig::default()
            };
            assert!(matches!(
                run_wasm_tool(&guest, &json!({"a": 2, "b": 3}), &tiny_input),
                Err(WasmSandboxError::InputTooLarge { .. })
            ));

            // Output cap: the digit-sum answer is 9 bytes; cap at 4.
            let tiny_output = WasmSandboxConfig {
                max_output_bytes: 4,
                ..WasmSandboxConfig::default()
            };
            assert!(matches!(
                run_wasm_tool(&guest, &json!({"a": 2, "b": 3}), &tiny_output),
                Err(WasmSandboxError::OutputTooLarge { size: 9, max: 4 })
            ));
        }
    }
}
