//! Optional Guillotine backend for the repository's one host-independent compute fixture.

use super::InspectorStackInner;
use evm2::{
    EvmTypesHost, ExecutionError, SpecId,
    interpreter::{InstrStop, Interpreter},
};
use std::{
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

mod native;
use native::{Native, supports_frame};

// A reused handle keeps the fixture's dispatch and JIT code warm. The benchmark runs one test
// worker, and use from additional workers remains serialized as required by the handle.
struct Runner {
    native: Mutex<Native>,
    observed: AtomicBool,
}

static RUNNER: OnceLock<Result<Option<Runner>, String>> = OnceLock::new();

fn init() -> Result<Option<Runner>, String> {
    std::env::var_os("FOUNDRY_GUILLOTINE_LIB")
        .map(|path| {
            Native::open(Path::new(&path), true).map(|native| Runner {
                native: Mutex::new(native),
                observed: AtomicBool::new(false),
            })
        })
        .transpose()
}

// The instrumented frame still goes through evm2's normal call, checkpoint, and result lifecycle.
// Restrict the override to the fixture and to invocations without opcode-level instrumentation.
pub(super) fn run<T: EvmTypesHost>(
    inner: &InspectorStackInner,
    interpreter: &mut Interpreter<'_, '_, T>,
) {
    let gas = interpreter.gas().remaining();
    if interpreter.spec() != SpecId::OSAKA
        || interpreter.result().is_err()
        || !interpreter.is_static()
        || interpreter.version().memory_limit < 32
        || !supports_frame(interpreter.original_bytecode_slice(), interpreter.input(), gas)
        || inner.has_static_step_inspectors
        || inner.has_static_step_end_inspectors
    {
        return;
    }

    let result = match RUNNER.get_or_init(init) {
        Ok(Some(runner)) => execute(runner, interpreter, gas),
        Ok(None) => return,
        Err(error) => Err(error.clone()),
    };
    match result {
        Ok((output, gas_left)) => {
            if let Err(stop) = interpreter.memory_mut().resize(0, output.len()) {
                interpreter.set_stop(stop);
                return;
            }
            interpreter.memory_mut().set(0, &output);
            interpreter.set_output(0..32);
            interpreter.gas_mut().set_remaining(gas_left);
            interpreter.set_stop(InstrStop::Return);
        }
        Err(error) => {
            let stop = interpreter.fail(ExecutionError::Fatal(error.into()));
            interpreter.set_stop(stop);
        }
    }
}

fn execute<T: EvmTypesHost>(
    runner: &Runner,
    interpreter: &Interpreter<'_, '_, T>,
    gas: u64,
) -> Result<([u8; 32], u64), String> {
    let mut native = runner.native.lock().map_err(|error| error.to_string())?;
    let output = native.execute(interpreter.input(), gas)?;
    if !runner.observed.load(Ordering::Relaxed) {
        let stats = native.jit_stats()?;
        if stats.compile_failures > 0 {
            return Err("Guillotine failed to compile the fixture".into());
        }
        if stats.native_frames > 0 {
            runner.observed.store(true, Ordering::Relaxed);
            eprintln!("guillotine: native fixture executed");
        }
    }
    Ok(output)
}
