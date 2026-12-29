//! The WASI runner: load an emitted command module into `wasmtime`, link the
//! four hand-written `wasi_snapshot_preview1` imports, call `_start`, and map
//! `proc_exit` to an exit code. The runner reads no guest layout: uncaught
//! exceptions and unhandled rejections are reported by the guest itself.

use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wasmtime::{Cache, Caller, Config, Engine, Linker, Memory, Module, Store};

use crate::abi;

const ERRNO_SUCCESS: i32 = 0;
const ERRNO_BADF: i32 = 8;
const ERRNO_FAULT: i32 = 21;
const ERRNO_INVAL: i32 = 28;
const ERRNO_IO: i32 = 29;

const FD_STDOUT: i32 = 1;
const FD_STDERR: i32 = 2;

const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;

/// Size of one `ciovec` (`buf: u32, buf_len: u32`) in guest memory.
const IOVEC_BYTES: u64 = 8;

/// The error `proc_exit` raises to unwind the guest back to the runner.
#[derive(Debug)]
struct Exit(i32);

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}", self.0)
    }
}

impl std::error::Error for Exit {}

/// The per-run state behind the `wasi_snapshot_preview1` imports.
#[derive(Debug)]
struct WasiCtx {
    sinks: Sinks,
    /// The origin of the monotonic clock.
    started: Instant,
    /// The xorshift64* state behind `random_get`; never zero.
    random: u64,
}

impl WasiCtx {
    fn new(sinks: Sinks) -> Self {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(0x9E37_79B9_7F4A_7C15);
        Self {
            sinks,
            started: Instant::now(),
            random: hasher.finish() | 1,
        }
    }

    /// Append `bytes` to fd 1 or fd 2.
    fn write(&self, fd: i32, bytes: &[u8]) -> Result<(), i32> {
        match &self.sinks {
            Sinks::Inherit if fd == FD_STDOUT => write_flushed(std::io::stdout().lock(), bytes),
            Sinks::Inherit => write_flushed(std::io::stderr().lock(), bytes),
            Sinks::Capture(capture) => {
                let target = if fd == FD_STDOUT {
                    &capture.stdout
                } else {
                    &capture.stderr
                };
                let mut buffer = lock(target);
                buffer.try_reserve(bytes.len()).map_err(|_| ERRNO_IO)?;
                buffer.extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    /// Overwrite `buf` with the next bytes of the random stream.
    fn fill_random(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(size_of::<u64>()) {
            self.random ^= self.random >> 12;
            self.random ^= self.random << 25;
            self.random ^= self.random >> 27;
            let bytes = self
                .random
                .wrapping_mul(0x2545_F491_4F6C_DD1D)
                .to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

fn write_flushed(mut out: impl Write, bytes: &[u8]) -> Result<(), i32> {
    out.write_all(bytes)
        .and_then(|()| out.flush())
        .map_err(|_| ERRNO_IO)
}

/// A captured stream; a panic while holding it cannot leave the bytes invalid.
fn lock(buffer: &Mutex<Vec<u8>>) -> MutexGuard<'_, Vec<u8>> {
    buffer.lock().unwrap_or_else(PoisonError::into_inner)
}

/// In-memory stdout and stderr of a run; clones share the same buffers.
#[derive(Debug, Clone)]
pub struct Capture {
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Capture {
    /// Fresh empty buffers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            stdout: Arc::default(),
            stderr: Arc::default(),
        }
    }

    /// Everything written to fd 1 so far.
    #[must_use]
    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&lock(&self.stdout)).into_owned()
    }

    /// Everything written to fd 2 so far.
    #[must_use]
    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&lock(&self.stderr)).into_owned()
    }
}

impl Default for Capture {
    fn default() -> Self {
        Self::new()
    }
}

/// Where a module's fd 1 and fd 2 go.
#[derive(Debug)]
pub enum Sinks {
    /// The process's real stdout and stderr.
    Inherit,
    /// In-memory buffers read back through the [`Capture`].
    Capture(Capture),
}

/// How a module run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOutcome {
    /// The `proc_exit` code, or `0` when `_start` returned.
    pub code: i32,
    /// Fuel consumed; `0` on an unmetered run.
    pub fuel: u64,
}

/// A finished store and instance, for reading results back.
struct Finished {
    outcome: RunOutcome,
    #[cfg(test)]
    store: Store<WasiCtx>,
    #[cfg(test)]
    instance: wasmtime::Instance,
}

/// Run the command module `wasm`.
///
/// With `fuel: Some(budget)` the engine meters fuel and
/// [`RunOutcome::fuel`] reports the amount consumed.
///
/// # Errors
///
/// Returns an error if the bytes are not a valid module, a required import or
/// `_start` is missing, or the guest traps (including running out of fuel).
pub fn run(wasm: &[u8], sinks: Sinks, fuel: Option<u64>) -> anyhow::Result<RunOutcome> {
    Ok(execute(wasm, sinks, fuel, None)?.outcome)
}

/// [`run`] without metering, keeping the module's native code in wasmtime's
/// on-disk cache so the next run of the same bytes skips compiling them. A
/// cache that cannot be opened only costs the reuse.
///
/// # Errors
///
/// As [`run`].
pub fn run_cached(wasm: &[u8], sinks: Sinks) -> anyhow::Result<RunOutcome> {
    Ok(execute(wasm, sinks, None, Cache::from_file(None).ok())?.outcome)
}

/// The wasm stack of a run: several times [`abi::RUNNER_STACK_BUDGET`], so the
/// guest's call-stack guard fires before the host stack runs out.
const WASM_STACK: usize = 64 << 20;

/// Run [`execute_on_stack`] on a thread whose stack holds [`WASM_STACK`].
fn execute(
    wasm: &[u8],
    sinks: Sinks,
    fuel: Option<u64>,
    cache: Option<Cache>,
) -> anyhow::Result<Finished> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(WASM_STACK + (8 << 20))
            .spawn_scoped(scope, || execute_on_stack(wasm, sinks, fuel, cache))?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

fn execute_on_stack(
    wasm: &[u8],
    sinks: Sinks,
    fuel: Option<u64>,
    cache: Option<Cache>,
) -> anyhow::Result<Finished> {
    let mut config = Config::new();
    // `Engine::new` rejects a `max_wasm_stack` above `async_stack_size`.
    config.max_wasm_stack(WASM_STACK);
    config.async_stack_size(WASM_STACK);
    config.consume_fuel(fuel.is_some());
    config.cache(cache);
    let engine = Engine::new(&config)?;
    let module = Module::new(&engine, wasm)?;
    let mut store = Store::new(&engine, WasiCtx::new(sinks));
    if let Some(budget) = fuel {
        store.set_fuel(budget)?;
    }
    let mut linker = Linker::new(&engine);
    link_wasi(&mut linker)?;
    let instance = linker.instantiate(&mut store, &module)?;
    let start = instance.get_typed_func::<(), ()>(&mut store, abi::START_EXPORT_NAME)?;
    let code = match start.call(&mut store, ()) {
        Ok(()) => 0,
        Err(err) => match err.downcast_ref::<Exit>() {
            Some(exit) => exit.0,
            None => return Err(err.into()),
        },
    };
    let consumed = match fuel {
        Some(budget) => budget.saturating_sub(store.get_fuel()?),
        None => 0,
    };
    Ok(Finished {
        outcome: RunOutcome {
            code,
            fuel: consumed,
        },
        #[cfg(test)]
        store,
        #[cfg(test)]
        instance,
    })
}

/// What a test reads back from a finished run.
#[cfg(test)]
pub(crate) struct Inspected {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// The final linear memory.
    pub(crate) memory: Vec<u8>,
    /// The i64 global exported as [`THROWN_PROBE_EXPORT`] (`0` when absent):
    /// emit layout tests re-export the in-flight exception global under it
    /// to reach a thrown heap block.
    pub(crate) thrown: u64,
}

/// Test-only: the export name under which emit layout tests re-export the
/// in-flight exception global of a module (emitted modules export only
/// `_start` and `memory`).
#[cfg(test)]
pub(crate) const THROWN_PROBE_EXPORT: &str = "thrown_probe";

/// Test-only: run `wasm` capturing its output, then read its final state.
#[cfg(test)]
pub(crate) fn run_inspect(wasm: &[u8]) -> anyhow::Result<Inspected> {
    let capture = Capture::new();
    let Finished {
        outcome,
        mut store,
        instance,
    } = execute(wasm, Sinks::Capture(capture.clone()), None, None)?;
    let memory = instance
        .get_memory(&mut store, abi::MEMORY_EXPORT_NAME)
        .map_or_else(Vec::new, |mem| mem.data(&store).to_vec());
    let thrown = instance
        .get_global(&mut store, THROWN_PROBE_EXPORT)
        .and_then(|global| global.get(&mut store).i64())
        .unwrap_or(0)
        .cast_unsigned();
    Ok(Inspected {
        code: outcome.code,
        stdout: capture.stdout(),
        stderr: capture.stderr(),
        memory,
        thrown,
    })
}

/// The guest's exported linear memory.
fn guest_memory(caller: &mut Caller<'_, WasiCtx>) -> Option<Memory> {
    caller
        .get_export(abi::MEMORY_EXPORT_NAME)
        .and_then(wasmtime::Extern::into_memory)
}

/// The byte range of a guest buffer, or `fault` when it does not fit in
/// `data`.
fn span(data: &[u8], ptr: i32, len: u64) -> Result<Range<usize>, i32> {
    let start = usize::try_from(ptr.cast_unsigned()).map_err(|_| ERRNO_FAULT)?;
    let len = usize::try_from(len).map_err(|_| ERRNO_FAULT)?;
    let end = start.checked_add(len).ok_or(ERRNO_FAULT)?;
    if end > data.len() {
        return Err(ERRNO_FAULT);
    }
    Ok(start..end)
}

/// The guest buffer described by entry `index` of the iovec array at `iovs`.
fn iovec(data: &[u8], iovs: i32, index: u32) -> Result<&[u8], i32> {
    let field = |offset: u64| -> Result<u32, i32> {
        let at = u64::from(iovs.cast_unsigned()) + u64::from(index) * IOVEC_BYTES + offset;
        let at = u32::try_from(at).map_err(|_| ERRNO_FAULT)?;
        let range = span(data, at.cast_signed(), 4)?;
        let bytes = data[range].first_chunk().ok_or(ERRNO_FAULT)?;
        Ok(u32::from_le_bytes(*bytes))
    };
    let ptr = field(0)?;
    let len = field(4)?;
    Ok(&data[span(data, ptr.cast_signed(), u64::from(len))?])
}

/// `fd_write`: every iovec and `nwritten` are validated before any output, so
/// a fault writes nothing.
fn fd_write(
    data: &mut [u8],
    wasi: &WasiCtx,
    (fd, iovs, iovs_len, nwritten): (i32, i32, i32, i32),
) -> Result<(), i32> {
    if fd != FD_STDOUT && fd != FD_STDERR {
        return Err(ERRNO_BADF);
    }
    let iovs_len = iovs_len.cast_unsigned();
    let mut total: u32 = 0;
    for index in 0..iovs_len {
        let len = u32::try_from(iovec(data, iovs, index)?.len()).map_err(|_| ERRNO_INVAL)?;
        total = total.checked_add(len).ok_or(ERRNO_INVAL)?;
    }
    let result = span(data, nwritten, 4)?;
    for index in 0..iovs_len {
        wasi.write(fd, iovec(data, iovs, index)?)?;
    }
    data[result].copy_from_slice(&total.to_le_bytes());
    Ok(())
}

/// `clock_time_get`: nanoseconds as a little-endian `u64` at `time`.
fn clock_time_get(data: &mut [u8], wasi: &WasiCtx, id: i32, time: i32) -> Result<(), i32> {
    let nanos = match id {
        CLOCK_REALTIME => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos()),
        CLOCK_MONOTONIC => wasi.started.elapsed().as_nanos(),
        _ => return Err(ERRNO_INVAL),
    };
    let nanos = u64::try_from(nanos).unwrap_or(u64::MAX);
    let range = span(data, time, 8)?;
    data[range].copy_from_slice(&nanos.to_le_bytes());
    Ok(())
}

/// The errno of a WASI call's result.
fn errno(result: Result<(), i32>) -> i32 {
    result.err().unwrap_or(ERRNO_SUCCESS)
}

/// The `wasi_snapshot_preview1` imports: exactly the four an emitted module
/// declares, so a module needing any other fails to instantiate.
fn link_wasi(linker: &mut Linker<WasiCtx>) -> anyhow::Result<()> {
    linker.func_wrap(
        abi::WASI_MODULE,
        abi::WASI_FD_WRITE_NAME,
        |mut caller: Caller<'_, WasiCtx>,
         fd: i32,
         iovs: i32,
         iovs_len: i32,
         nwritten: i32|
         -> i32 {
            let Some(memory) = guest_memory(&mut caller) else {
                return ERRNO_FAULT;
            };
            let (data, wasi) = memory.data_and_store_mut(&mut caller);
            errno(fd_write(data, wasi, (fd, iovs, iovs_len, nwritten)))
        },
    )?;
    linker.func_wrap(
        abi::WASI_MODULE,
        abi::WASI_CLOCK_TIME_GET_NAME,
        |mut caller: Caller<'_, WasiCtx>, id: i32, _precision: i64, time: i32| -> i32 {
            let Some(memory) = guest_memory(&mut caller) else {
                return ERRNO_FAULT;
            };
            let (data, wasi) = memory.data_and_store_mut(&mut caller);
            errno(clock_time_get(data, wasi, id, time))
        },
    )?;
    linker.func_wrap(
        abi::WASI_MODULE,
        abi::WASI_RANDOM_GET_NAME,
        |mut caller: Caller<'_, WasiCtx>, buf: i32, buf_len: i32| -> i32 {
            let Some(memory) = guest_memory(&mut caller) else {
                return ERRNO_FAULT;
            };
            let (data, wasi) = memory.data_and_store_mut(&mut caller);
            errno(
                span(data, buf, u64::from(buf_len.cast_unsigned())).map(|range| {
                    wasi.fill_random(&mut data[range]);
                }),
            )
        },
    )?;
    linker.func_wrap(
        abi::WASI_MODULE,
        abi::WASI_PROC_EXIT_NAME,
        |code: i32| -> wasmtime::Result<()> { Err(wasmtime::Error::new(Exit(code))) },
    )?;
    Ok(())
}
