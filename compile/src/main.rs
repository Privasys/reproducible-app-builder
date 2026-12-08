// Copyright (c) Privasys. All rights reserved.
// Licensed under the GNU Affero General Public License v3.0. See LICENSE file for details.

//! AOT compiler for WASM components targeting Enclave OS.
//!
//! This tool pre-compiles a WASM Component (`.wasm`) into a native
//! code artefact (`.cwasm`) that can be loaded inside the SGX enclave
//! via `Component::deserialize`.
//!
//! # Why AOT?
//!
//! Cranelift JIT compilation inside SGX is impractical:
//!   - SGX2 EDMM page operations are orders of magnitude slower
//!     than normal `mmap`/`mprotect`.
//!   - Debug builds of Cranelift are especially slow.
//!   - Even release builds take 20+ minutes for a small component.
//!
//! AOT compilation runs on the host (outside the enclave) at full
//! speed, then the enclave simply deserializes the pre-compiled
//! native code — essentially a fast `memcpy` + relocation fixup.
//!
//! # Important
//!
//! The **wasmtime version** and **Engine configuration** in this tool
//! MUST exactly match what the enclave uses.  If they diverge, the
//! enclave will reject the `.cwasm` with a version mismatch error.
//!
//! # Usage
//!
//! ```bash
//! enclave-os-wasm-compile input.wasm -o output.cwasm
//! ```

use clap::Parser;
use std::path::PathBuf;
use wasmtime::{Config, Engine};
use wasmtime::component::Component;

#[derive(Parser)]
#[command(name = "enclave-os-wasm-compile")]
#[command(about = "AOT-compile a WASM Component for Enclave OS")]
struct Cli {
    /// Path to the input `.wasm` Component file.
    input: PathBuf,

    /// Path for the output `.cwasm` (pre-compiled) file.
    /// Defaults to `<input>.cwasm`.
    #[arg(short, long)]
    output: Option<PathBuf>,
}

/// Build the wasmtime Engine configuration.
///
/// **This MUST stay in sync with `WasmEngine::new()` in
/// `crates/enclave-os-wasm/src/engine.rs`.**
///
/// Any mismatch will cause `Component::deserialize` inside the
/// enclave to fail with a configuration error.
fn build_engine_config() -> Config {
    let mut config = Config::new();

    // ── Core settings ──────────────────────────────────────────
    config.wasm_component_model(true);
    config.wasm_multi_memory(true);
    config.wasm_simd(true);

    // Pinned proposal set + SGX codegen — MUST match the enclave's
    // WasmEngine::new() in enclave-os-mini/crates/enclave-os-wasm/src/engine.rs.
    config.wasm_gc(true);
    config.wasm_function_references(true);
    config.wasm_exceptions(true);
    config.native_unwind_info(false);
    config.signals_based_traps(false);

    // Fuel metering — compute billing's primary dimension. Must be enabled
    // at BOTH compile time (here) and runtime (the enclave engine): a
    // fuel-enabled runtime rejects a .cwasm compiled without fuel support,
    // so this flag and the enclave's consume_fuel roll together (apps built
    // before this flag need a rebuild to run on a fuel-enabled enclave).
    config.consume_fuel(true);

    // ── SGX-appropriate limits ─────────────────────────────────
    config.memory_reservation(4 * 1024 * 1024);
    config.memory_guard_size(64 * 1024);

    // ── No CoW / no disk-backed images ─────────────────────────
    config.memory_init_cow(false);

    // ── wasmtime 51 line only: fixed CPU target and the runtime's stack ──
    // Compile for a fixed feature set every SGX host of the fleet has,
    // not for the build machine's CPU: the wasmtime 51 runtime refuses a
    // module that needs a CPU feature it cannot confirm (ISA-flags check).
    // MUST stay a subset of what the enclave's CPU-feature cache reports.
    // Enabled by the `pin-x86-64-v3` feature (build-image.yml sets it for
    // line 51), so the compilers of the older lines are unchanged.
    #[cfg(feature = "pin-x86-64-v3")]
    {
        // The same wasm stack limit the enclave engine sets (512 KiB).
        config.max_wasm_stack(512 * 1024);
    }
    #[cfg(feature = "pin-x86-64-v3")]
    {
        config
            .target("x86_64-unknown-linux-gnu")
            .expect("x86_64-unknown-linux-gnu is a supported target");
        for flag in [
            "has_cmpxchg16b", "has_sse3", "has_ssse3", "has_sse41", "has_sse42",
            "has_popcnt", "has_avx", "has_avx2", "has_fma", "has_bmi1", "has_bmi2",
            "has_lzcnt",
        ] {
            // SAFETY: only enables x86-64-v3 ISA flags, all present on the hosts.
            unsafe {
                config.cranelift_flag_enable(flag);
            }
        }
    }

    // ── Optimization level ─────────────────────────────────────
    // Use Speed for AOT — compilation time is not a concern on the
    // host, and the generated code runs faster inside the enclave.
    config.cranelift_opt_level(wasmtime::OptLevel::Speed);

    config
}

fn main() {
    let cli = Cli::parse();

    // Determine output path
    let output = cli.output.unwrap_or_else(|| {
        let mut out = cli.input.clone();
        out.set_extension("cwasm");
        out
    });

    // Read input WASM
    let wasm_bytes = std::fs::read(&cli.input).unwrap_or_else(|e| {
        eprintln!("error: cannot read '{}': {}", cli.input.display(), e);
        std::process::exit(1);
    });
    eprintln!(
        "Input : {} ({} bytes)",
        cli.input.display(),
        wasm_bytes.len()
    );

    // Create engine with matching config
    let config = build_engine_config();
    let engine = Engine::new(&config).unwrap_or_else(|e| {
        eprintln!("error: engine creation failed: {}", e);
        std::process::exit(1);
    });

    // AOT compile
    eprintln!("Compiling...");

    // Detect whether the input is a Component or a core Module.
    // Component Model binaries start with the component preamble:
    // \0asm followed by the component layer version (0d 00 01 00).
    // Core modules start with \0asm followed by (01 00 00 00).
    let is_component = wasm_bytes.len() >= 8
        && wasm_bytes[0..4] == [0x00, 0x61, 0x73, 0x6d]
        && wasm_bytes[4] != 0x01; // component layer version != 1

    if !is_component {
        eprintln!("Note: input appears to be a core WASM module, not a Component.");
        eprintln!("      Enclave OS requires Component Model binaries.");
        eprintln!("      Build with `cargo component build` or wrap the module.");
    }

    let cwasm = engine.precompile_component(&wasm_bytes).unwrap_or_else(|e| {
        eprintln!("error: compilation failed: {}", e);
        if !is_component {
            eprintln!();
            eprintln!("hint: The input file is a core WebAssembly module, not a Component.");
            eprintln!("      Enclave OS uses the Component Model. Ensure your project:");
            eprintln!("      1. Has a wit/ directory with world definitions");
            eprintln!("      2. Is built with `cargo component build --release`");
            eprintln!("      3. Targets wasm32-wasip1 or wasm32-wasip2");
        }
        std::process::exit(1);
    });

    // Verify round-trip (optional sanity check)
    unsafe {
        Component::deserialize(&engine, &cwasm).unwrap_or_else(|e| {
            eprintln!("error: deserialize sanity check failed: {}", e);
            std::process::exit(1);
        });
    }

    // Write output
    std::fs::write(&output, &cwasm).unwrap_or_else(|e| {
        eprintln!("error: cannot write '{}': {}", output.display(), e);
        std::process::exit(1);
    });

    eprintln!(
        "Output: {} ({} bytes)",
        output.display(),
        cwasm.len()
    );
    eprintln!("Done.");
}
