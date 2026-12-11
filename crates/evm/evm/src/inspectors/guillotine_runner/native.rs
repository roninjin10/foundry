use libloading::Library;
use std::{
    ffi::{CStr, c_char, c_void},
    path::Path,
    ptr::NonNull,
};

pub const PROGRAM: [u8; 26] = [
    0x5f, 0x35, 0x61, 0x04, 0x00, 0x5b, 0x90, 0x60, 0x01, 0x01, 0x90, 0x60, 0x01, 0x90, 0x03, 0x80,
    0x60, 0x05, 0x57, 0x50, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
];

const ADDRESS: [u8; 20] = [0x10; 20];
pub const FRAME_GAS: u64 = 38_935;
const TX_GAS_LIMIT: u64 = 16_777_216;
const TX_BASE_GAS: u64 = 21_000;
const MAX_INPUT_GAS: u64 = 32 * 16;

pub fn supports_frame(code: &[u8], input: &[u8], gas: u64) -> bool {
    code == PROGRAM
        && input.len() == 32
        && (FRAME_GAS..=TX_GAS_LIMIT - TX_BASE_GAS - MAX_INPUT_GAS).contains(&gas)
}

#[repr(C)]
struct Options {
    size: u32,
    cold: bool,
    jit: bool,
    fusion: bool,
    threshold: u32,
    cold_osr_gas: u64,
}

#[repr(C)]
struct Block {
    number: u64,
    timestamp: u64,
    gas_limit: u64,
    beneficiary: [u8; 20],
    base_fee: u64,
    chain_id: u64,
    difficulty: u64,
    prev_randao: [u8; 32],
}

#[repr(C)]
struct Call {
    caller: [u8; 20],
    to: [u8; 20],
    value: [u8; 32],
    input: *const u8,
    input_len: usize,
    gas: u64,
    kind: u8,
    salt: [u8; 32],
}

// The prefix of the v4 C ABI's EvmResult. The library owns the full result.
#[repr(C)]
struct ResultPrefix {
    success: bool,
    gas_left: u64,
    output: *const u8,
    output_len: usize,
    error_message: *const c_char,
}

// The pinned library is built for this 64-bit C ABI.
const _: () = {
    assert!(size_of::<Options>() == 24);
    assert!(size_of::<Block>() == 104);
    assert!(size_of::<Call>() == 136);
    assert!(std::mem::offset_of!(Call, salt) == 97);
    assert!(size_of::<ResultPrefix>() == 40);
};

#[repr(C)]
#[derive(Default)]
pub struct JitStats {
    pub native_frames: u64,
    pub interpreted_frames: u64,
    pub unhashed_frames: u64,
    pub compile_failures: u64,
}

pub struct Native {
    handle: NonNull<c_void>,
    call: unsafe extern "C" fn(*mut c_void, *const Call) -> *mut ResultPrefix,
    release: unsafe extern "C" fn(*mut ResultPrefix),
    destroy: unsafe extern "C" fn(*mut c_void),
    stats: unsafe extern "C" fn(*mut c_void, *mut JitStats) -> bool,
    last_error: unsafe extern "C" fn() -> *const c_char,
    _library: Library,
}

// The native handle has no thread affinity. Calls and destruction require exclusive access.
unsafe impl Send for Native {}

impl Native {
    pub fn open(path: &Path, jit: bool) -> Result<Self, String> {
        // The caller selects the trusted Guillotine ABI v4 shared library.
        unsafe {
            let library = Library::new(path).map_err(|error| error.to_string())?;
            let init: unsafe extern "C" fn() = lookup(&library, b"guillotine_init")?;
            let defaults: unsafe extern "C" fn(*mut Options) =
                lookup(&library, b"guillotine_execution_options_default")?;
            let supported: unsafe extern "C" fn() -> bool =
                lookup(&library, b"guillotine_jit_supported")?;
            if jit && !supported() {
                return Err("Guillotine JIT is unavailable on this host".into());
            }
            let create: unsafe extern "C" fn(*const Block, *const Options) -> *mut c_void =
                lookup(&library, b"guillotine_evm_create_with_options")?;
            let set_code: unsafe extern "C" fn(*mut c_void, *const u8, *const u8, usize) -> bool =
                lookup(&library, b"guillotine_set_code")?;
            let call = lookup(&library, b"guillotine_call")?;
            let release = lookup(&library, b"guillotine_free_result")?;
            let destroy = lookup(&library, b"guillotine_evm_destroy")?;
            let stats = lookup(&library, b"guillotine_get_jit_stats")?;
            let last_error: unsafe extern "C" fn() -> *const c_char =
                lookup(&library, b"guillotine_get_last_error")?;
            let mut options = std::mem::MaybeUninit::<Options>::uninit();
            defaults(options.as_mut_ptr());
            let mut options = options.assume_init();
            options.cold = false;
            options.jit = jit;
            options.fusion = true;
            options.threshold = 1;
            let block = Block {
                number: 1,
                timestamp: 1,
                gas_limit: 30_000_000,
                beneficiary: [0; 20],
                base_fee: 0,
                chain_id: 1,
                difficulty: 0,
                prev_randao: [0; 32],
            };
            init();
            let handle =
                NonNull::new(create(&block, &options)).ok_or_else(|| error_string(last_error()))?;
            let native = Self {
                handle,
                call,
                release,
                destroy,
                stats,
                last_error,
                _library: library,
            };
            if !set_code(
                native.handle.as_ptr(),
                ADDRESS.as_ptr(),
                PROGRAM.as_ptr(),
                PROGRAM.len(),
            ) {
                return Err(error_string(last_error()));
            }
            Ok(native)
        }
    }

    pub fn execute(&mut self, input: &[u8], gas: u64) -> Result<([u8; 32], u64), String> {
        // guillotine_call meters transaction intrinsic gas. Add only the Osaka legacy call's
        // intrinsic cost so the supplied frame sees the same starting gas as the host's frame.
        // The fixture has no access list or value transfer and burns more than the calldata floor.
        let intrinsic = TX_BASE_GAS
            + input
                .iter()
                .map(|byte| if *byte == 0 { 4 } else { 16 })
                .sum::<u64>();
        let params = Call {
            caller: [0; 20],
            to: ADDRESS,
            value: [0; 32],
            input: input.as_ptr(),
            input_len: input.len(),
            gas: gas + intrinsic,
            kind: 0,
            salt: [0; 32],
        };
        // The input remains readable through the call and the result remains owned by the library
        // until its release function runs. The v4 ABI exposes a valid output buffer on success.
        unsafe {
            let result = NonNull::new((self.call)(self.handle.as_ptr(), &params))
                .ok_or_else(|| error_string((self.last_error)()))?;
            let view = result.as_ref();
            let output = if !view.success {
                Err(error_string(view.error_message))
            } else if view.output_len != 32
                || view.output.is_null()
                || gas.checked_sub(FRAME_GAS) != Some(view.gas_left)
            {
                Err("Guillotine returned an invalid compute frame result".into())
            } else {
                Ok((view.output.cast::<[u8; 32]>().read(), view.gas_left))
            };
            (self.release)(result.as_ptr());
            output
        }
    }

    pub fn jit_stats(&mut self) -> Result<JitStats, String> {
        let mut stats = JitStats::default();
        // ABI v4 writes the counters into this structure for a JIT-enabled handle.
        if unsafe { (self.stats)(self.handle.as_ptr(), &mut stats) } {
            Ok(stats)
        } else {
            Err(unsafe { error_string((self.last_error)()) })
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // The handle was created by this still-loaded library, and we own it.
        unsafe { (self.destroy)(self.handle.as_ptr()) };
    }
}

unsafe fn lookup<T: Copy>(library: &Library, symbol: &[u8]) -> Result<T, String> {
    // The caller specifies the exact ABI signature of each symbol.
    unsafe { library.get::<T>(symbol) }
        .map(|function| *function)
        .map_err(|error| error.to_string())
}

unsafe fn error_string(message: *const c_char) -> String {
    if message.is_null() {
        return "Guillotine returned no error message".into();
    }
    // Guillotine keeps the NUL-terminated error valid while this invocation reads it.
    unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned()
}
