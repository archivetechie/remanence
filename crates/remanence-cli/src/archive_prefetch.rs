//! Bounded member read-ahead for CLI archive builds. One scoped producer owns
//! at most one source file; the format writer still owns framing and validation.
//! The four queued buffers, one pending send/read and one consumer buffer bound
//! payload allocation to six 4 MiB buffers, independent of the member count.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use time::OffsetDateTime;

use super::{ArchiveBuildInputFile, FormatError, RemTarEntryType};

const READ_SIZE: usize = 4 * 1024 * 1024;
const QUEUE_SIZE: usize = 4;

/// Sample at build entry, before planning. Only short backoffs need an
/// Instant deadline, even with a distant end or a full u64 allowance.
pub(super) struct WaitBudget {
    allowance: Duration,
    window: Option<Window>,
}

struct Window {
    end: OffsetDateTime,
    origin: Instant,
    initial: Duration,
}

fn utc_left(end: OffsetDateTime, now: OffsetDateTime) -> Duration {
    (end - now).try_into().unwrap_or_default()
}

impl WaitBudget {
    pub(super) fn start(seconds: u64, end: Option<OffsetDateTime>) -> Self {
        let budget = Self {
            allowance: Duration::from_secs(seconds),
            window: None,
        };
        if seconds == 0 && end.is_none() {
            return budget;
        }

        let mut context = PrefetchContext {
            budget,
            #[cfg(test)]
            hooks: test_support::current(),
        };
        // A wide bracket can charge time before the UTC sample twice. Retry
        // twice at most, always using the leading instant of the chosen pair.
        let mut earlier = [None; 2];
        let mut rejected = 0;
        loop {
            let origin = context.now();
            let utc = context.utc();
            let Some(end) = end else {
                return context.budget;
            };
            let trailing = context.now();
            let mut initial = utc_left(end, utc);
            if trailing.duration_since(origin) > Duration::from_millis(1)
                && rejected < earlier.len()
            {
                earlier[rejected] = Some((trailing, initial));
                rejected += 1;
                continue;
            }

            // Even a rejected sample bounds the window on rollback. Only
            // elapsed time after its trailing instant is certain.
            for (at, left) in earlier.into_iter().flatten() {
                initial = initial.min(left.saturating_sub(origin.duration_since(at)));
            }
            #[cfg(test)]
            if let Some(hooks) = &context.hooks {
                hooks.invocation(origin, utc, end);
            }
            context.budget.window = Some(Window {
                end,
                origin,
                initial,
            });
            return context.budget;
        }
    }
}

struct PrefetchContext {
    budget: WaitBudget,
    #[cfg(test)]
    hooks: Option<std::sync::Arc<test_support::Hooks>>,
}

struct Buffer {
    bytes: Vec<u8>,
    #[cfg(test)]
    hooks: Option<std::sync::Arc<test_support::Hooks>>,
}

impl Buffer {
    fn new(_context: &PrefetchContext) -> Self {
        #[cfg(test)]
        let hooks = &_context.hooks;
        #[cfg(test)]
        if let Some(hooks) = hooks {
            hooks.buffer_opened();
        }
        Self {
            bytes: vec![0; READ_SIZE],
            #[cfg(test)]
            hooks: hooks.clone(),
        }
    }
}

#[cfg(test)]
impl Drop for Buffer {
    fn drop(&mut self) {
        if let Some(hooks) = &self.hooks {
            hooks.buffer_closed();
        }
    }
}

enum Event {
    Data(Buffer),
    Error(io::Error, Option<String>),
    EarlyEof,
}

struct Packet {
    member: usize,
    event: Event,
}

/// The receiver is shared only on the writer thread. Its last owner is dropped
/// before joining the producer, including when the writer refuses a member.
pub(super) struct ArchiveBuildReader {
    member: usize,
    remaining: u64,
    receiver: Rc<Receiver<Packet>>,
    buffer: Option<Buffer>,
    offset: usize,
    pub(super) diagnostic: Option<String>,
    disconnected: bool,
    #[cfg(test)]
    hooks: Option<std::sync::Arc<test_support::Hooks>>,
}

impl Read for ArchiveBuildReader {
    fn read(&mut self, destination: &mut [u8]) -> io::Result<usize> {
        if destination.is_empty() || self.remaining == 0 {
            return Ok(0);
        }
        if self.buffer.is_none() {
            let packet = self.receiver.recv().map_err(|_| {
                self.disconnected = true;
                io::Error::other("read-ahead failed: producer disconnected")
            })?;
            if packet.member != self.member {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "read-ahead member {} arrived for member {}",
                        packet.member, self.member
                    ),
                ));
            }
            match packet.event {
                Event::Data(buffer) => {
                    if buffer.bytes.is_empty() || buffer.bytes.len() as u64 > self.remaining {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid read-ahead buffer length",
                        ));
                    }
                    self.buffer = Some(buffer);
                    self.offset = 0;
                    #[cfg(test)]
                    if let Some(hooks) = &self.hooks {
                        hooks.park(self.member);
                        hooks.taken(self.member);
                    }
                }
                Event::Error(error, diagnostic) => {
                    self.diagnostic = diagnostic;
                    self.remaining = 0;
                    return Err(error);
                }
                Event::EarlyEof => {
                    self.remaining = 0;
                    return Ok(0);
                }
            }
        }
        let buffer = self.buffer.as_ref().expect("received member buffer");
        let count = destination.len().min(buffer.bytes.len() - self.offset);
        destination[..count].copy_from_slice(&buffer.bytes[self.offset..self.offset + count]);
        self.offset += count;
        self.remaining -= count as u64;
        if self.offset == buffer.bytes.len() || self.remaining == 0 {
            self.buffer = None;
        }
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            hooks.delivered(self.member, count);
        }
        Ok(count)
    }
}

/// Run the actual writer within the producer's scope and explicitly join after
/// releasing all receivers. Only consumed member diagnostics override the writer.
pub(super) fn run<T>(
    inputs: &[ArchiveBuildInputFile],
    budget: WaitBudget,
    context: &str,
    write: impl FnOnce(&mut [ArchiveBuildReader]) -> Result<T, FormatError>,
) -> Result<(T, Vec<SourceWait>), String> {
    let cancelled = &AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_SIZE);
        #[cfg(test)]
        let hooks = test_support::current();
        let producer_context = PrefetchContext {
            budget,
            #[cfg(test)]
            hooks: hooks.clone(),
        };
        let start = |work| {
            #[cfg(test)]
            if let Some(hooks) = &hooks {
                if hooks.behavior == test_support::Behavior::StartError {
                    hooks.state.lock().unwrap().injected = true;
                    return Err(io::Error::from_raw_os_error(libc::EAGAIN));
                }
            }
            std::thread::Builder::new().spawn_scoped(scope, work)
        };
        let producer = start(move || {
            #[cfg(test)]
            let _exit = test_support::ProducerExit(producer_context.hooks.clone());
            let mut waits = Vec::new();
            produce(inputs, sender, producer_context, cancelled, &mut waits);
            waits
        })
        .map_err(|error| format!("read-ahead failed: {error}"))?;
        let receiver = Rc::new(receiver);
        let mut readers: Vec<_> = inputs
            .iter()
            .enumerate()
            .map(|(member, input)| ArchiveBuildReader {
                member,
                remaining: if input.entry_type == RemTarEntryType::Regular {
                    input.size_bytes
                } else {
                    0
                },
                receiver: receiver.clone(),
                buffer: None,
                offset: 0,
                diagnostic: None,
                disconnected: false,
                #[cfg(test)]
                hooks: hooks.clone(),
            })
            .collect();
        drop(receiver);
        let result = write(&mut readers);
        cancelled.store(true, Ordering::Release);
        #[cfg(test)]
        if let Some(h) = &hooks {
            h.wake();
        }
        let diagnostic = readers
            .iter_mut()
            .find_map(|reader| reader.diagnostic.take());
        let disconnected = readers.iter().any(|reader| reader.disconnected);
        drop(readers);
        let joined = producer.join();
        #[cfg(test)]
        if let Some(hooks) = &hooks {
            hooks.state.lock().unwrap().joined = true;
        }
        if let Some(diagnostic) = diagnostic {
            return Err(diagnostic);
        }
        // A genuine writer refusal wins over a simultaneous producer failure.
        // A SourceIo manufactured by a disconnect instead reports the producer.
        if !disconnected {
            if let Err(error) = &result {
                return Err(format!("{context}: {error}"));
            }
        }
        let waits = match joined {
            Ok(waits) => waits,
            Err(panic) => {
                let detail = panic
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("producer panicked with a non-string payload");
                return Err(format!("read-ahead failed: {detail}"));
            }
        };
        if disconnected {
            return Err("read-ahead failed: producer disconnected".to_string());
        }
        result
            .map(|value| (value, waits))
            .map_err(|error| format!("{context}: {error}"))
    })
}

struct PayloadFile {
    file: File,
    #[cfg(test)]
    hooks: Option<std::sync::Arc<test_support::Hooks>>,
}

#[cfg(test)]
impl Drop for PayloadFile {
    fn drop(&mut self) {
        if let Some(hooks) = &self.hooks {
            hooks.file_closed();
        }
    }
}

const SOURCE_DROP_ERRNOS: [i32; 12] = [4, 5, 11, 100, 101, 103, 104, 107, 110, 112, 113, 116];

fn source_drop_errno(error: &io::Error) -> Option<i32> {
    error
        .raw_os_error()
        .filter(|n| SOURCE_DROP_ERRNOS.contains(n))
}

#[derive(serde::Serialize, Debug)]
pub(super) struct SourceWait {
    member_index: usize,
    offset: u64,
    errno: i32,
    seconds: f64,
    outcome: &'static str,
}

struct Episode {
    start: Instant,
    errno: i32,
    delay: Duration,
    saved: Event,
}

impl PrefetchContext {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            let mut s = hooks.state.lock().unwrap();
            s.rfu_reads.0 += 1;
            return hooks.origin + s.elapsed;
        }
        Instant::now()
    }

    fn utc(&self) -> OffsetDateTime {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            let mut s = hooks.state.lock().unwrap();
            s.rfu_reads.1 += 1;
            if s.invocation.is_none() {
                if let Some((elapsed, shift)) = s.rfu_entry.pop_front() {
                    s.elapsed += elapsed;
                    s.utc_shift += shift;
                }
            }
            return s.utc();
        }
        OffsetDateTime::now_utc()
    }

    fn left(&self, start: Instant, now: Instant) -> Duration {
        let allowance = self
            .budget
            .allowance
            .saturating_sub(now.duration_since(start));
        let Some(window) = &self.budget.window else {
            return allowance;
        };
        allowance.min(utc_left(window.end, self.utc())).min(
            window
                .initial
                .saturating_sub(now.duration_since(window.origin)),
        )
    }

    // Check before operations and after successes. Errors keep their own
    // diagnostics. Reuse the read's completion sample when charging the wait.
    fn check(&self, episode: &mut Option<Episode>) -> Result<Duration, Failure> {
        let Some(wait) = episode.as_ref() else {
            return Ok(Duration::ZERO);
        };
        let now = self.now();
        if self.left(wait.start, now).is_zero() {
            return Err(Failure {
                event: episode.take().unwrap().saved,
                retry: None,
            });
        }
        Ok(now.duration_since(wait.start))
    }

    fn sleep(&self, step: Duration, _cancelled: &AtomicBool) {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            return hooks.sleep(step, _cancelled);
        }
        std::thread::sleep(step);
    }

    // Only payload open, descriptor stat and read can start or extend an episode.
    fn failure(
        &self,
        error: io::Error,
        operation: Option<(&str, &std::path::Path)>,
        episode: Option<&Episode>,
    ) -> Failure {
        let retry = source_drop_errno(&error).and_then(|errno| {
            if self.budget.allowance.is_zero() {
                return None;
            }
            let at = self.now();
            // Latch exhaustion before formatting or closing the descriptor.
            // UTC can roll back before backoff gets another look.
            let start = episode.map_or(at, |wait| wait.start);
            if self.left(start, at).is_zero() {
                return None;
            }
            Some((at, errno))
        });
        let diagnostic =
            operation.map(|(op, path)| format!("{op} input {}: {error}", path.display()));
        Failure {
            event: Event::Error(error, diagnostic),
            retry,
        }
    }

    fn backoff(&self, episode: &mut Episode, cancelled: &AtomicBool) -> bool {
        // Use the short backoff as the deadline. The full u64 allowance
        // need never be added to an Instant. A late wake consumes real time.
        let until = self.now() + episode.delay;
        episode.delay = (episode.delay * 2).min(Duration::from_secs(5));
        loop {
            if cancelled.load(Ordering::Acquire) {
                return false;
            }
            let now = self.now();
            let left = self.left(episode.start, now);
            if left.is_zero() {
                return false;
            }
            if now >= until {
                return true;
            }
            self.sleep(
                (until - now).min(left).min(Duration::from_secs(1)),
                cancelled,
            );
        }
    }
}

struct Failure {
    event: Event,
    retry: Option<(Instant, i32)>,
}
impl Failure {
    fn invalid(diagnostic: String) -> Self {
        Self {
            event: Event::Error(
                io::Error::new(io::ErrorKind::InvalidData, diagnostic.clone()),
                Some(diagnostic),
            ),
            retry: None,
        }
    }
}

fn open_payload(
    context: &PrefetchContext,
    input: &ArchiveBuildInputFile,
    member: usize,
    offset: u64,
    baseline: &mut Option<std::fs::Metadata>,
    episode: &mut Option<Episode>,
) -> Result<PayloadFile, Failure> {
    let path = &input.source_path;
    context.check(episode)?;
    #[cfg(test)]
    if let Some(h) = &context.hooks {
        h.before_open(member);
        h.operation(test_support::Op::Open, member, offset)
            .map_err(|e| context.failure(e, Some(("open", path)), episode.as_ref()))?;
    }
    let file =
        File::open(path).map_err(|e| context.failure(e, Some(("open", path)), episode.as_ref()))?;
    #[cfg(test)]
    if let Some(h) = &context.hooks {
        h.file_opened();
    }
    let mut file = PayloadFile {
        file,
        #[cfg(test)]
        hooks: context.hooks.clone(),
    };
    context.check(episode)?;
    #[cfg(test)]
    if let Some(h) = &context.hooks {
        h.operation(test_support::Op::Stat, member, offset)
            .map_err(|e| context.failure(e, Some(("stat", path)), episode.as_ref()))?;
    }
    let metadata = file
        .file
        .metadata()
        .map_err(|e| context.failure(e, Some(("stat", path)), episode.as_ref()))?;
    context.check(episode)?;
    let changed = |field: &str| {
        Failure::invalid(format!(
            "source map line {} changed during the share wait: {field}",
            member + 2
        ))
    };
    // An open or stat failure can leave us recovering without a baseline.
    if episode.is_some() && !metadata.is_file() {
        return Err(changed("file type"));
    }
    let Some(first) = baseline.as_ref() else {
        if metadata.len() != input.size_bytes {
            return Err(Failure::invalid(format!(
                "input {} changed size while building: expected {}, got {}",
                path.display(),
                input.size_bytes,
                metadata.len()
            )));
        }
        *baseline = Some(metadata);
        return Ok(file);
    };
    if metadata.len() != first.len() {
        return Err(changed("size"));
    }
    if metadata.mtime() != first.mtime() || metadata.mtime_nsec() != first.mtime_nsec() {
        return Err(changed("mtime"));
    }
    // A reconnect may renumber an unchanged file. The writer verifies the
    // complete delivered payload against the required catalogue hash.

    let seek_error = |error: io::Error| {
        let diagnostic = format!("seek input {}: {error}", path.display());
        Failure {
            event: Event::Error(error, Some(diagnostic)),
            retry: None,
        }
    };
    context.check(episode)?;
    #[cfg(test)]
    let wrong_position = if let Some(h) = &context.hooks {
        matches!(
            h.operation(test_support::Op::Seek, member, offset)
                .map_err(seek_error)?,
            Some(test_support::Effect::WrongSeek)
        )
    } else {
        false
    };
    let position = file
        .file
        .seek(SeekFrom::Start(offset))
        .map_err(seek_error)?;
    context.check(episode)?;
    #[cfg(test)]
    let position = position + u64::from(wrong_position);
    if position != offset {
        return Err(Failure::invalid(format!(
            "seek input {}: expected {offset}, got {position}",
            path.display()
        )));
    }
    Ok(file)
}

fn produce(
    inputs: &[ArchiveBuildInputFile],
    sender: SyncSender<Packet>,
    mut context: PrefetchContext,
    cancelled: &AtomicBool,
    waits: &mut Vec<SourceWait>,
) {
    #[cfg(test)]
    let hooks = &context.hooks;
    #[cfg(test)]
    if let Some(h) = hooks {
        h.state.lock().unwrap().allowance = context.budget.allowance.as_secs();
    }
    for (member, input) in inputs.iter().enumerate() {
        if input.entry_type != RemTarEntryType::Regular || input.size_bytes == 0 {
            continue;
        }
        let mut baseline = None;
        let mut remaining = input.size_bytes;
        let mut episode: Option<Episode> = None;
        let mut current: Option<PayloadFile> = None;
        'reads: while remaining > 0 {
            // We reach another read only after the previous packet was sent.
            // Queued bytes and the writer's current buffer already count.
            let offset = input.size_bytes - remaining;
            let recovering = episode.is_some();
            if recovering && cancelled.load(Ordering::Acquire) {
                return;
            }
            let opened = match current.take() {
                Some(file) => Ok(file),
                None => open_payload(&context, input, member, offset, &mut baseline, &mut episode),
            };
            let failure = match opened {
                Err(failure) => failure,
                Ok(mut file) => 'payload: {
                    let mut buffer = Buffer::new(&context);
                    let limit = usize::try_from(remaining.min(READ_SIZE as u64))
                        .expect("read buffer fits usize");
                    #[cfg(test)]
                    let limit = if hooks.as_ref().is_some_and(|hooks| {
                        hooks.member == member
                            && hooks.behavior == test_support::Behavior::ShortReadError
                    }) {
                        limit.min(17)
                    } else {
                        limit
                    };
                    if let Err(failure) = context.check(&mut episode) {
                        break 'payload failure;
                    }
                    #[cfg(test)]
                    let read = match hooks
                        .as_ref()
                        .and_then(|hooks| hooks.read_override(member, offset))
                    {
                        Some(test_support::ReadOverride::Result(result)) => result,
                        Some(test_support::ReadOverride::Disconnect) => return,
                        Some(test_support::ReadOverride::Short(n)) => {
                            file.file.read(&mut buffer.bytes[..limit.min(n)])
                        }
                        None => file.file.read(&mut buffer.bytes[..limit]),
                    };
                    #[cfg(not(test))]
                    let read = file.file.read(&mut buffer.bytes[..limit]);

                    if episode.is_some() && cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    let count = match read {
                        Ok(count) => count,
                        Err(error) => {
                            break 'payload context.failure(error, None, episode.as_ref())
                        }
                    };
                    let elapsed = match context.check(&mut episode) {
                        Ok(elapsed) => elapsed,
                        Err(failure) => break 'payload failure,
                    };
                    if count == 0 {
                        break 'payload Failure {
                            event: Event::EarlyEof,
                            retry: None,
                        };
                    }
                    if let Some(wait) = episode.take() {
                        context.budget.allowance = context.budget.allowance.saturating_sub(elapsed);
                        waits.push(SourceWait {
                            member_index: member,
                            offset,
                            errno: wait.errno,
                            seconds: elapsed.as_secs_f64(),
                            outcome: "resumed",
                        });
                    }
                    buffer.bytes.truncate(count);
                    remaining -= count as u64;
                    if remaining == 0 {
                        drop(file);
                    } else {
                        current = Some(file);
                    }
                    if !send(
                        &sender,
                        Packet {
                            member,
                            event: Event::Data(buffer),
                        },
                        &context,
                    ) {
                        return;
                    }
                    #[cfg(test)]
                    if let Some(h) = hooks {
                        h.state
                            .lock()
                            .unwrap()
                            .ranges
                            .push((member, offset, count as u64));
                    }
                    continue 'reads;
                }
            };
            // Both the descriptor and pending buffer have left scope.
            let event = if let Some((at, errno)) = failure.retry {
                let mut wait = match episode.take() {
                    Some(wait) => Episode {
                        errno,
                        saved: failure.event,
                        ..wait
                    },
                    None => Episode {
                        start: at,
                        errno,
                        delay: Duration::from_secs(1),
                        saved: failure.event,
                    },
                };
                if context.backoff(&mut wait, cancelled) {
                    episode = Some(wait);
                    continue 'reads;
                }
                wait.saved
            } else {
                failure.event
            };
            // An eligible first error can already have exhausted the window.
            let eligible =
                matches!(&event, Event::Error(error, _) if source_drop_errno(error).is_some());
            if (recovering || eligible) && cancelled.load(Ordering::Acquire) {
                return;
            }
            send(&sender, Packet { member, event }, &context);
            return;
        }
    }
}

fn send(sender: &SyncSender<Packet>, packet: Packet, _context: &PrefetchContext) -> bool {
    #[cfg(test)]
    let hooks = &_context.hooks;
    #[cfg(test)]
    let (member, data) = (packet.member, matches!(packet.event, Event::Data(_)));
    #[cfg(test)]
    let sent = match sender.try_send(packet) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(packet)) => {
            if let Some(hooks) = hooks {
                hooks.full(member);
            }
            sender.send(packet).is_ok()
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    };
    #[cfg(not(test))]
    let sent = sender.send(packet).is_ok();
    #[cfg(test)]
    if let Some(hooks) = hooks {
        if sent && data {
            hooks.enqueued(member);
        }
        if !sent {
            hooks.state.lock().unwrap().cancelled_send = true;
        }
    }
    sent
}

/// Hooks belong to one build's initiating thread and are explicitly passed to
/// its producer. Parallel CLI tests cannot see or consume one another's hooks.
#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use remanence_library::{
        BlockSink, TapeIoError, TapeIoErrorKind, TapePosition, WriteFilemarksOutcome, WriteOutcome,
    };
    use std::cell::RefCell;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    const GUARD: Duration = Duration::from_secs(5);
    thread_local! { static ACTIVE: RefCell<Option<Arc<Hooks>>> = const { RefCell::new(None) }; }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Behavior {
        Count,
        Overlap,
        ReadError,
        ShortReadError,
        FullReadError,
        FullSinkError,
        Eof,
        Panic,
        Disconnect,
        LengthChange,
        StartError,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Op {
        Open,
        Stat,
        Seek,
        Read,
    }

    #[derive(Debug)]
    pub(crate) enum Effect {
        Fail(i32),
        Other(&'static str),
        Short(usize),
        WrongSeek,
        Eof,
        Delay(u64, Option<i32>),
        // Independent monotonic and UTC increments in milliseconds, then result.
        Timed(u64, i64, Box<Effect>),
        Pass,
        Edit,
    }

    pub(crate) type Step = (Op, usize, u64, Effect);

    #[derive(Debug, Default, PartialEq, Eq)]
    pub(crate) enum Gate {
        #[default]
        None,
        Queue,
        Cancel,
    }
    #[derive(Default, Debug)]
    pub(crate) struct State {
        pub(crate) script: std::collections::VecDeque<Step>,
        pub(crate) trace: Vec<(Op, usize, u64, u64)>,
        pub(crate) ranges: Vec<(usize, u64, u64)>,
        pub(crate) elapsed: Duration,
        pub(crate) utc_shift: time::Duration,
        // Monotonic and UTC read counts, also captured at pair acceptance.
        pub(crate) rfu_reads: (usize, usize),
        pub(crate) rfu_entry_reads: (usize, usize),
        // Advance elapsed time and adjust UTC relative to it before each entry UTC read.
        pub(crate) rfu_entry: std::collections::VecDeque<(Duration, time::Duration)>,
        pub(crate) rfu_close: Option<(usize, Duration, time::Duration)>,
        pub(crate) invocation: Option<(Duration, OffsetDateTime, Option<OffsetDateTime>)>,
        pub(crate) sleeps: Vec<Duration>,
        pub(crate) oversleep: Duration,
        pub(crate) gate: Gate,
        pub(crate) sleeping: bool,
        pub(crate) parked: bool,
        pub(crate) snapshot: Option<(usize, usize, usize, usize)>,
        pub(crate) allowance: u64,

        pub(crate) enqueues: usize,
        pub(crate) taken: usize,
        pub(crate) full: bool,
        pub(crate) held: bool,
        pub(crate) sample: Option<usize>,
        pub(crate) timed_out: bool,
        pub(crate) open: usize,
        pub(crate) opens: usize,
        pub(crate) closes: usize,
        pub(crate) max_open: usize,
        pub(crate) buffers: usize,
        pub(crate) max_buffers: usize,
        pub(crate) delivered: usize,
        pub(crate) injected: bool,
        pub(crate) before_open: bool,
        pub(crate) exited: bool,
        pub(crate) joined: bool,
        pub(crate) cancelled_send: bool,
        pub(crate) lengths: Option<(u64, u64)>,
    }

    impl State {
        pub(super) fn utc(&self) -> OffsetDateTime {
            OffsetDateTime::UNIX_EPOCH + self.elapsed + self.utc_shift
        }
    }

    pub(crate) struct Hooks {
        pub(super) origin: Instant,
        pub(crate) member: usize,
        pub(crate) behavior: Behavior,
        pub(crate) state: Mutex<State>,
        changed: Condvar,
        edit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        action: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Hooks {
        pub(crate) fn new(member: usize, behavior: Behavior) -> Arc<Self> {
            Arc::new(Self {
                origin: Instant::now(),
                member,
                behavior,
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
                edit: Mutex::new(None),
                action: Mutex::new(None),
            })
        }

        pub(super) fn invocation(&self, origin: Instant, utc: OffsetDateTime, end: OffsetDateTime) {
            let mut s = self.state.lock().unwrap();
            s.rfu_entry_reads = s.rfu_reads;
            s.invocation = Some((origin.duration_since(self.origin), utc, Some(end)));
        }

        pub(crate) fn set_before_open(&self, action: impl FnOnce() + Send + 'static) {
            *self.action.lock().unwrap() = Some(Box::new(action));
        }

        pub(crate) fn script(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
            Self::rfu_script(7, steps)
        }

        pub(crate) fn rfu_script(
            member: usize,
            steps: impl IntoIterator<Item = Step>,
        ) -> Arc<Self> {
            let hooks = Self::new(member, Behavior::Count);
            hooks.state.lock().unwrap().script = steps.into_iter().collect();
            hooks
        }

        pub(crate) fn on_edit(&self, action: impl FnOnce() + Send + 'static) {
            *self.edit.lock().unwrap() = Some(Box::new(action));
        }

        // Repeated coordinates consume successive occurrences in script order.
        pub(super) fn operation(
            &self,
            op: Op,
            member: usize,
            offset: u64,
        ) -> io::Result<Option<Effect>> {
            let mut s = self.state.lock().unwrap();
            let ms = s.elapsed.as_millis() as u64;
            s.trace.push((op, member, offset, ms));
            if !s
                .script
                .front()
                .is_some_and(|step| (step.0, step.1, step.2) == (op, member, offset))
            {
                return Ok(None);
            }
            let (_, _, _, mut effect) = s.script.pop_front().unwrap();
            if let Effect::Timed(ms, utc_ms, result) = effect {
                s.elapsed += Duration::from_millis(ms);
                s.utc_shift += time::Duration::milliseconds(utc_ms - ms as i64);
                effect = *result;
            }
            match effect {
                Effect::Pass => {}
                Effect::Edit => {
                    drop(s);
                    self.edit.lock().unwrap().take().unwrap()();
                }
                Effect::Delay(ms, errno) => {
                    s.elapsed += Duration::from_millis(ms);
                    if let Some(errno) = errno {
                        return Err(io::Error::from_raw_os_error(errno));
                    }
                }
                Effect::Fail(errno) => return Err(io::Error::from_raw_os_error(errno)),
                Effect::Other(text) => return Err(io::Error::other(text)),
                other => return Ok(Some(other)),
            }
            Ok(None)
        }

        // Independent of the older full-queue gate. Park after recv, before
        // copying any bytes, until the producer is inside its first sleep.
        pub(super) fn park(&self, member: usize) {
            let mut s = self.state.lock().unwrap();
            if s.parked || !matches!((&s.gate, member), (Gate::Queue, 7) | (Gate::Cancel, 0)) {
                return;
            }
            s.parked = true;
            self.changed.notify_all();
            let (mut s, timeout) = self
                .changed
                .wait_timeout_while(s, GUARD, |s| !s.sleeping && !s.exited)
                .unwrap();
            s.timed_out |= timeout.timed_out();
        }

        pub(super) fn sleep(&self, step: Duration, cancelled: &AtomicBool) {
            let mut s = self.state.lock().unwrap();
            let extra = std::mem::take(&mut s.oversleep);
            s.elapsed += step + extra;
            s.sleeps.push(step);
            if s.gate == Gate::None || s.sleeping {
                return;
            }
            let (mut s, timeout) = self
                .changed
                .wait_timeout_while(s, GUARD, |s| !s.parked)
                .unwrap();
            s.timed_out |= timeout.timed_out();
            s.snapshot = Some((s.buffers, s.open, s.enqueues, s.delivered));
            s.sleeping = true;
            self.changed.notify_all();
            if s.gate == Gate::Cancel {
                let (mut s, timeout) = self
                    .changed
                    .wait_timeout_while(s, GUARD, |_| !cancelled.load(Ordering::Acquire))
                    .unwrap();
                s.timed_out |= timeout.timed_out();
            }
        }

        pub(super) fn wake(&self) {
            let _guard = self.state.lock().unwrap();
            self.changed.notify_all();
        }

        fn holds_consumer(&self) -> bool {
            matches!(
                self.behavior,
                Behavior::Overlap | Behavior::FullReadError | Behavior::FullSinkError
            )
        }

        pub(super) fn before_open(&self, member: usize) {
            if member == self.member {
                self.state.lock().unwrap().before_open = true;
                // This gate executes after planning and immediately before the
                // actual payload open; source edits cannot race planning.
                if let Some(action) = self.action.lock().unwrap().take() {
                    action();
                }
            }
        }

        pub(super) fn file_opened(&self) {
            let mut s = self.state.lock().unwrap();
            s.open += 1;
            s.opens += 1;
            s.max_open = s.max_open.max(s.open);
        }
        pub(super) fn file_closed(&self) {
            let mut s = self.state.lock().unwrap();
            s.open -= 1;
            s.closes += 1;
            if let Some((close, elapsed, shift)) = s.rfu_close {
                if s.closes == close {
                    s.elapsed += elapsed;
                    s.utc_shift += shift;
                    s.rfu_close = None;
                }
            }
        }
        pub(super) fn buffer_opened(&self) {
            let mut s = self.state.lock().unwrap();
            s.buffers += 1;
            s.max_buffers = s.max_buffers.max(s.buffers);
        }
        pub(super) fn buffer_closed(&self) {
            self.state.lock().unwrap().buffers -= 1;
        }

        pub(super) fn enqueued(&self, member: usize) {
            if member != self.member {
                return;
            }
            let mut s = self.state.lock().unwrap();
            s.enqueues += 1;
            // Make the first hand-off the starting point for the overlap count.
            // No later enqueue is held back in the unmutated implementation.
            if self.holds_consumer() && s.enqueues == 1 {
                let expected = s.enqueues;
                let (next, timeout) = self
                    .changed
                    .wait_timeout_while(s, GUARD, |s| s.taken < expected)
                    .unwrap();
                s = next;
                s.timed_out |= timeout.timed_out() && s.taken < expected;
            }
        }

        pub(super) fn full(&self, member: usize) {
            if member != self.member {
                return;
            }
            let mut s = self.state.lock().unwrap();
            // A full queue before the first hand-off is irrelevant to overlap.
            if s.held {
                s.full = true;
                self.changed.notify_all();
            }
        }

        pub(super) fn taken(&self, member: usize) {
            if member != self.member {
                return;
            }
            let mut s = self.state.lock().unwrap();
            s.taken += 1;
            self.changed.notify_all();
            if self.holds_consumer() && s.taken == 1 {
                s.held = true;
                let (mut next, timeout) = self
                    .changed
                    .wait_timeout_while(s, GUARD, |s| !s.full)
                    .unwrap();
                next.timed_out |= timeout.timed_out() && !next.full;
                next.sample = Some(next.enqueues.saturating_sub(1));
                // On timeout too, release the gate so the mutation fails by
                // assertion after the build joins, never by a hung process.
                next.held = false;
                self.changed.notify_all();
            }
        }

        pub(super) fn delivered(&self, member: usize, count: usize) {
            if member == self.member {
                self.state.lock().unwrap().delivered += count;
            }
        }

        pub(super) fn read_override(&self, member: usize, offset: u64) -> Option<ReadOverride> {
            match self.operation(Op::Read, member, offset) {
                Err(error) => return Some(ReadOverride::Result(Err(error))),
                Ok(Some(Effect::Short(limit))) => return Some(ReadOverride::Short(limit)),
                Ok(Some(Effect::Eof)) => return Some(ReadOverride::Result(Ok(0))),
                Ok(None) => {}
                _ => panic!("invalid read script"),
            }
            if member != self.member {
                return None;
            }
            let threshold = if self.behavior == Behavior::ShortReadError {
                17
            } else if self.behavior == Behavior::FullReadError {
                5 * READ_SIZE as u64
            } else {
                READ_SIZE as u64
            };
            if offset < threshold {
                return None;
            }
            let result = match self.behavior {
                Behavior::ReadError | Behavior::ShortReadError | Behavior::FullReadError => Some(
                    ReadOverride::Result(Err(io::Error::from_raw_os_error(libc::EIO))),
                ),
                Behavior::Eof => Some(ReadOverride::Result(Ok(0))),
                Behavior::Disconnect => Some(ReadOverride::Disconnect),
                Behavior::Panic => panic!("injected producer panic"),
                _ => None,
            };
            if result.is_some() {
                self.state.lock().unwrap().injected = true;
            }
            result
        }

        pub(crate) fn assert_finished(&self) {
            let s = self.state.lock().unwrap();
            assert!(s.exited && s.joined, "producer not joined: {s:?}");
            assert!(!s.timed_out, "read-ahead gate timed out: {s:?}");
            assert_eq!(s.open, 0, "{s:?}");
            assert_eq!(s.opens, s.closes, "{s:?}");
            assert!(s.max_open <= 1, "{s:?}");
            assert_eq!(s.buffers, 0, "{s:?}");
            assert!(s.max_buffers <= 6, "{s:?}");
        }
    }

    pub(super) enum ReadOverride {
        Short(usize),
        Result(io::Result<usize>),
        Disconnect,
    }
    pub(super) struct ProducerExit(pub(super) Option<Arc<Hooks>>);
    impl Drop for ProducerExit {
        fn drop(&mut self) {
            if let Some(hooks) = &self.0 {
                hooks.state.lock().unwrap().exited = true;
                hooks.changed.notify_all();
            }
        }
    }

    pub(super) fn current() -> Option<Arc<Hooks>> {
        ACTIVE.with(|active| active.borrow().clone())
    }

    pub(crate) fn with_hooks<T>(hooks: &Arc<Hooks>, body: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                ACTIVE.with(|active| *active.borrow_mut() = None);
            }
        }
        ACTIVE.with(|active| {
            assert!(active.borrow().is_none(), "nested build hook");
            *active.borrow_mut() = Some(hooks.clone());
        });
        let _reset = Reset;
        {
            let mut s = hooks.state.lock().unwrap();
            s.rfu_reads = (0, 0);
            s.rfu_entry_reads = (0, 0);
            s.invocation = None;
        }
        body()
    }

    /// Change the file only after the actual sync and before the length check.
    pub(crate) fn after_sync(path: &std::path::Path) {
        if let Some(hooks) = current() {
            if hooks.behavior == Behavior::LengthChange {
                let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
                let original = file.metadata().unwrap().len();
                file.set_len(original + 1).unwrap();
                hooks.state.lock().unwrap().lengths = Some((original, original + 1));
            }
        }
    }

    /// Only the plaintext library-test writer is wrapped; production and the
    /// encrypted envelope sink are unaffected by this failure injection.
    pub(crate) struct Sink<'a, S: BlockSink> {
        inner: &'a mut S,
    }
    impl<'a, S: BlockSink> Sink<'a, S> {
        pub(crate) fn new(inner: &'a mut S) -> Self {
            Self { inner }
        }
    }
    impl<S: BlockSink> BlockSink for Sink<'_, S> {
        fn write_block(&mut self, bytes: &[u8]) -> Result<WriteOutcome, TapeIoError> {
            if let Some(hooks) = current() {
                let mut s = hooks.state.lock().unwrap();
                if hooks.behavior == Behavior::FullSinkError && s.sample.is_some() {
                    s.injected = true;
                    return Err(TapeIoError::new(TapeIoErrorKind::OperationFailed(
                        "injected sink failure".to_string(),
                    )));
                }
            }
            self.inner.write_block(bytes)
        }
        fn write_filemarks(&mut self, count: u32) -> Result<WriteFilemarksOutcome, TapeIoError> {
            self.inner.write_filemarks(count)
        }
        fn position(&mut self) -> Result<TapePosition, TapeIoError> {
            self.inner.position()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(member: usize, remaining: u64, receiver: Rc<Receiver<Packet>>) -> ArchiveBuildReader {
        ArchiveBuildReader {
            member,
            remaining,
            receiver,
            buffer: None,
            offset: 0,
            diagnostic: None,
            disconnected: false,
            hooks: None,
        }
    }

    /// Boundary and error handling use the same reader as the production build.
    #[test]
    fn archive_build_read_ahead_reader_boundaries_and_errors() {
        let (sender, receiver) = mpsc::sync_channel(4);
        let receiver = Rc::new(receiver);
        let mut first = reader(0, 3, receiver.clone());
        let mut next = reader(1, 1, receiver.clone());
        // Empty destination must not wait on the currently empty channel.
        assert_eq!(first.read(&mut []).unwrap(), 0);
        sender
            .send(Packet {
                member: 0,
                event: Event::Data(Buffer {
                    bytes: b"abc".to_vec(),
                    hooks: None,
                }),
            })
            .unwrap();
        sender
            .send(Packet {
                member: 1,
                event: Event::Data(Buffer {
                    bytes: b"d".to_vec(),
                    hooks: None,
                }),
            })
            .unwrap();
        let mut bytes = [0; 8];
        assert_eq!(first.read(&mut bytes).unwrap(), 3);
        assert_eq!(&bytes[..3], b"abc");
        assert!(first.buffer.is_none());
        assert_eq!(first.read(&mut bytes).unwrap(), 0);
        assert_eq!(next.read(&mut bytes).unwrap(), 1);
        assert_eq!(bytes[0], b'd');
        assert!(next.buffer.is_none());
        sender
            .send(Packet {
                member: 3,
                event: Event::EarlyEof,
            })
            .unwrap();
        let mut wrong = reader(2, 1, receiver.clone());
        assert_eq!(
            wrong.read(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        sender
            .send(Packet {
                member: 4,
                event: Event::Error(io::Error::from_raw_os_error(libc::EIO), None),
            })
            .unwrap();
        let mut error = reader(4, 1, receiver);
        assert_eq!(
            error.read(&mut bytes).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        assert!(error.diagnostic.is_none());
    }
}
