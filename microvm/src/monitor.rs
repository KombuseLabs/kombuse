//! How loaded the host and its running machines are, measured from the
//! host: the host's processors, memory and pressure, and for every machine
//! [`crate::machines`] lists, its VMM process and helpers. On Linux from
//! `/proc` (pressure stall information); on macOS from the kernel's
//! counters ([`Proc::system`]: Mach host statistics, `sysctl`,
//! `proc_pid_rusage`), with the memory pressure level in place of PSI.
//! Elsewhere [`Proc::host`] is an error.
//!
//! A [`Snapshot`] is what the counters say at one moment; [`load`] turns
//! two of them into rates. A value the kernel did not give stays absent,
//! never 0: a kernel without pressure stall information has no
//! `pressure`, a process whose `io` file cannot be read has no `io`.
//!
//! ```
//! use microvm::monitor::Proc;
//!
//! let root = std::env::temp_dir().join(format!("proc-doc-{}", std::process::id()));
//! std::fs::create_dir_all(root.join("pressure")).unwrap();
//! std::fs::write(root.join("stat"), "cpu  10 0 10 80 0 0 0 0 0 0\ncpu0 10 0 10 80 0 0 0 0 0 0\n").unwrap();
//! std::fs::write(root.join("meminfo"), "MemTotal: 2048 kB\nMemAvailable: 1024 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n").unwrap();
//! let host = Proc::at(&root).host().unwrap();
//! assert_eq!(host.cpus, 1);
//! assert_eq!(host.memory.available_kib, Some(1024));
//! assert!(host.pressure.memory.is_none());
//! std::fs::remove_dir_all(&root).unwrap();
//! ```

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::backend::BackendId;
use crate::machines::{self, Notice};
use crate::spec::{Machine, Owner};

/// Where the kernel's counters are read: `/proc`, or a directory laid out
/// like it, for tests.
#[derive(Clone, Debug)]
pub struct Proc {
    root: PathBuf,
    /// The kernel's own counters (macOS) in place of `root`.
    darwin: bool,
}

/// The kernel's level of memory pressure, where it names one (macOS:
/// `kern.memorystatus_vm_pressure_level`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryLevel {
    /// Nothing is short.
    Normal,
    /// The kernel compresses and asks programs to give memory back.
    Warn,
    /// The kernel ends programs to get memory.
    Critical,
}

/// The host's counters at one moment.
#[derive(Clone, Debug, PartialEq)]
pub struct HostSample {
    /// Online processors.
    pub cpus: u32,
    /// Clock ticks spent since boot, all processors together.
    pub cpu_total: u64,
    /// Of those, idle or waiting for I/O.
    pub cpu_idle: u64,
    /// Memory, from `meminfo`.
    pub memory: Memory,
    /// Pressure stall information, where the kernel has it.
    pub pressure: Pressures,
    /// The memory pressure level, where the kernel names one (macOS).
    pub memory_level: Option<MemoryLevel>,
}

/// The host's memory, in KiB, each as `meminfo` gave it (on macOS: the
/// physical memory, and what could be given out without swapping: free
/// (speculative included), purgeable and file-backed pages).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Memory {
    /// `MemTotal`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_kib: Option<u64>,
    /// `MemAvailable`: what can be given out without swapping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_kib: Option<u64>,
    /// `SwapTotal`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_total_kib: Option<u64>,
    /// `SwapFree`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_free_kib: Option<u64>,
}

impl Memory {
    /// Swap in use, in KiB.
    pub fn swap_used_kib(&self) -> Option<u64> {
        Some(self.swap_total_kib?.saturating_sub(self.swap_free_kib?))
    }
}

/// Pressure stall information of the processors, memory and I/O.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Pressures {
    /// `pressure/cpu`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<Pressure>,
    /// `pressure/memory`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<Pressure>,
    /// `pressure/io`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub io: Option<Pressure>,
}

/// One resource's pressure: the share of time, in percent, in which some
/// or all runnable tasks waited for it, averaged over 10 and 60 seconds.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Pressure {
    /// `some avg10`.
    pub some_avg10: f64,
    /// `some avg60`.
    pub some_avg60: f64,
    /// `full avg10`; absent where the kernel gives no `full` line.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_avg10: Option<f64>,
    /// `full avg60`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_avg60: Option<f64>,
}

/// A process's counters at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessSample {
    /// Clock ticks it ran, in user and kernel mode.
    pub cpu_ticks: u64,
    /// Resident memory, `VmRSS` of `status`, in KiB.
    pub rss_kib: Option<u64>,
    /// Bytes it read from storage, `read_bytes` of `io`.
    pub read_bytes: Option<u64>,
    /// Bytes it wrote to storage, `write_bytes` of `io`.
    pub write_bytes: Option<u64>,
}

/// The host and every running machine at one moment.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// When it was taken.
    pub taken: Instant,
    /// Clock ticks per second.
    pub ticks_per_second: u64,
    /// The host.
    pub host: HostSample,
    /// The machines, in the order of their start.
    pub machines: Vec<MachineSample>,
}

/// One machine at one moment.
#[derive(Clone, Debug)]
pub struct MachineSample {
    /// Its notice.
    pub notice: Notice,
    /// Its VMM; `None` when it ended while it was read.
    pub vmm: Option<ProcessSample>,
    /// Its helpers, in the notice's order; `None` for one that has ended.
    pub helpers: Vec<Option<ProcessSample>>,
    /// Its state as its VMM names it (`Running`, `Paused`); `None` without
    /// an API ([`crate::control`]) or when it did not answer.
    pub state: Option<String>,
    /// Its balloon and the guest's memory as the guest reports it; `None`
    /// as `state`.
    pub balloon: Option<crate::control::Balloon>,
}

/// The host's load between two snapshots.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HostLoad {
    /// Online processors.
    pub cpus: u32,
    /// The share of all processors' time that was not idle, in percent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    /// Memory at the later snapshot.
    pub memory: Memory,
    /// Pressure at the later snapshot.
    pub pressure: Pressures,
    /// The memory pressure level at the later snapshot, where the kernel
    /// names one (macOS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_level: Option<MemoryLevel>,
}

/// One machine's load between two snapshots.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MachineLoad {
    /// [`Notice::id`].
    pub id: String,
    /// Its backend.
    pub backend: BackendId,
    /// The VMM's process.
    pub pid: u32,
    /// When it started, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// What it was given.
    pub machine: Machine,
    /// Who started it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
    /// The run's directory.
    pub dir: PathBuf,
    /// The time the VMM and its helpers ran, as a share of the machine's
    /// processors, in percent: 100 is every processor busy. The VMM's own
    /// threads can take it a little past 100. Absent for a machine first
    /// seen in the later snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    /// Resident memory of the VMM and its helpers, in KiB: what the guest
    /// has touched, which does not shrink without a balloon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_kib: Option<u64>,
    /// Bytes per second read from storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_bps: Option<u64>,
    /// Bytes per second written to storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_bps: Option<u64>,
    /// The VMM and each helper on its own.
    pub parts: Vec<PartLoad>,
    /// Its state, as its VMM names it; absent without an API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The guest's memory and the balloon, as the guest reports them;
    /// absent without an API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balloon: Option<crate::control::Balloon>,
}

/// One process of a machine.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PartLoad {
    /// `vmm`, or the helper's role.
    pub role: String,
    /// Its process.
    pub pid: u32,
    /// As [`MachineLoad::cpu_pct`], for this process alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_pct: Option<f64>,
    /// Its resident memory, in KiB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rss_kib: Option<u64>,
}

/// The load between two snapshots.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Load {
    /// Milliseconds between them.
    pub interval_ms: u64,
    /// The host.
    pub host: HostLoad,
    /// The machines of the later snapshot.
    pub machines: Vec<MachineLoad>,
}

impl Proc {
    /// This computer's counters: `/proc` on Linux, the kernel's own on
    /// macOS.
    pub fn system() -> Proc {
        Proc {
            root: PathBuf::from("/proc"),
            darwin: cfg!(target_os = "macos"),
        }
    }

    /// A directory laid out like `/proc`.
    pub fn at(root: &Path) -> Proc {
        Proc {
            root: root.to_owned(),
            darwin: false,
        }
    }

    /// The clock ticks per second the process times of [`Proc::process`]
    /// are counted in.
    pub fn ticks_per_second(&self) -> u64 {
        if self.darwin {
            1_000_000_000
        } else {
            ticks_per_second()
        }
    }

    /// The host's counters. An error where they cannot be read: no `stat`
    /// under the root, a platform with neither `/proc` nor macOS's.
    pub fn host(&self) -> io::Result<HostSample> {
        #[cfg(target_os = "macos")]
        if self.darwin {
            return darwin::host();
        }
        let stat = std::fs::read_to_string(self.root.join("stat"))?;
        let (cpus, cpu_total, cpu_idle) = parse_stat(&stat)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat has no cpu line"))?;
        let memory = std::fs::read_to_string(self.root.join("meminfo"))
            .map(|text| parse_meminfo(&text))
            .unwrap_or_default();
        let pressure = |name: &str| {
            std::fs::read_to_string(self.root.join("pressure").join(name))
                .ok()
                .and_then(|text| parse_pressure(&text))
        };
        Ok(HostSample {
            cpus,
            cpu_total,
            cpu_idle,
            memory,
            pressure: Pressures {
                cpu: pressure("cpu"),
                memory: pressure("memory"),
                io: pressure("io"),
            },
            memory_level: None,
        })
    }

    /// The counters of `pid`, when it runs and, with `start`, started then
    /// ([`machines::process_start`]).
    pub fn process(&self, pid: u32, start: Option<u64>) -> Option<ProcessSample> {
        #[cfg(target_os = "macos")]
        if self.darwin {
            return darwin::process(pid, start);
        }
        let dir = self.root.join(pid.to_string());
        let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
        let fields = stat_fields(&stat)?;
        if let Some(start) = start
            && fields.get(19)?.parse::<u64>().ok()? != start
        {
            return None;
        }
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        let rss_kib = std::fs::read_to_string(dir.join("status"))
            .ok()
            .and_then(|text| kib(&text, "VmRSS:"));
        let io = std::fs::read_to_string(dir.join("io")).ok();
        let io_field = |name: &str| {
            io.as_deref()?
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|rest| rest.trim().parse().ok())
        };
        Some(ProcessSample {
            cpu_ticks: utime + stime,
            rss_kib,
            read_bytes: io_field("read_bytes:"),
            write_bytes: io_field("write_bytes:"),
        })
    }

    /// The host and every machine `machines` lists, now.
    pub fn snapshot(&self, machines: Option<&Path>) -> io::Result<Snapshot> {
        let taken = Instant::now();
        let host = self.host()?;
        let notices = machines.map(machines::list).unwrap_or_default();
        let machines = notices
            .into_iter()
            .map(|notice| MachineSample {
                state: notice
                    .control
                    .as_deref()
                    .and_then(|c| crate::control::state(c).ok()),
                balloon: notice
                    .control
                    .as_deref()
                    .and_then(|c| crate::control::balloon(c).ok()),
                vmm: self.process(notice.pid, notice.pid_start),
                helpers: notice
                    .helpers
                    .iter()
                    .map(|h| self.process(h.pid, h.pid_start))
                    .collect(),
                notice,
            })
            .collect();
        Ok(Snapshot {
            taken,
            ticks_per_second: self.ticks_per_second(),
            host,
            machines,
        })
    }
}

/// The clock ticks per second the kernel counts process times in.
pub fn ticks_per_second() -> u64 {
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks).ok().filter(|&t| t > 0).unwrap_or(100)
}

/// The load between `earlier` and `later`.
pub fn load(earlier: &Snapshot, later: &Snapshot) -> Load {
    let elapsed = later.taken.saturating_duration_since(earlier.taken);
    let seconds = elapsed.as_secs_f64();
    let total = later.host.cpu_total.saturating_sub(earlier.host.cpu_total);
    let idle = later.host.cpu_idle.saturating_sub(earlier.host.cpu_idle);
    let host = HostLoad {
        cpus: later.host.cpus,
        cpu_pct: (total > 0).then(|| round(100.0 * (1.0 - idle as f64 / total as f64))),
        memory: later.host.memory,
        pressure: later.host.pressure,
        memory_level: later.host.memory_level,
    };
    let tps = later.ticks_per_second as f64;
    let share = |before: Option<&ProcessSample>, now: &ProcessSample, cpus: u32| {
        let before = before?;
        (seconds > 0.0).then(|| {
            let ran = now.cpu_ticks.saturating_sub(before.cpu_ticks) as f64 / tps;
            round(100.0 * ran / seconds / f64::from(cpus.max(1)))
        })
    };
    let rate = |before: Option<u64>, now: Option<u64>| {
        let ran = now?.checked_sub(before?)?;
        (seconds > 0.0).then(|| (ran as f64 / seconds) as u64)
    };
    let machines = later
        .machines
        .iter()
        .map(|m| {
            let before = earlier.machines.iter().find(|e| e.notice.id == m.notice.id);
            let cpus = m.notice.machine.cpus;
            let mut parts = Vec::new();
            let mut processes = vec![(
                "vmm".to_owned(),
                m.notice.pid,
                m.vmm,
                before.and_then(|b| b.vmm),
            )];
            for (index, helper) in m.notice.helpers.iter().enumerate() {
                processes.push((
                    helper.role.clone(),
                    helper.pid,
                    m.helpers.get(index).copied().flatten(),
                    before.and_then(|b| b.helpers.get(index).copied().flatten()),
                ));
            }
            let mut cpu_sum: Option<f64> = Some(0.0);
            let mut rss_sum: Option<u64> = Some(0);
            let (mut read, mut write) = (None::<u64>, None::<u64>);
            for (role, pid, now, then) in processes {
                let cpu = now.as_ref().and_then(|now| share(then.as_ref(), now, cpus));
                let rss = now.and_then(|now| now.rss_kib);
                if now.is_some() {
                    cpu_sum = cpu_sum.zip(cpu).map(|(a, b)| a + b);
                    rss_sum = rss_sum.zip(rss).map(|(a, b)| a + b);
                }
                if role == "vmm" {
                    if now.is_none() {
                        cpu_sum = None;
                        rss_sum = None;
                    }
                    read = rate(
                        then.and_then(|t| t.read_bytes),
                        now.and_then(|n| n.read_bytes),
                    );
                    write = rate(
                        then.and_then(|t| t.write_bytes),
                        now.and_then(|n| n.write_bytes),
                    );
                }
                parts.push(PartLoad {
                    role,
                    pid,
                    cpu_pct: cpu,
                    rss_kib: rss,
                });
            }
            MachineLoad {
                id: m.notice.id.clone(),
                backend: m.notice.backend,
                pid: m.notice.pid,
                started_at_ms: m.notice.started_at_ms,
                machine: m.notice.machine,
                owner: m.notice.owner.clone(),
                dir: m.notice.dir.clone(),
                cpu_pct: cpu_sum.map(round),
                rss_kib: rss_sum,
                read_bps: read,
                write_bps: write,
                parts,
                state: m.state.clone(),
                balloon: m.balloon,
            }
        })
        .collect();
    Load {
        interval_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        host,
        machines,
    }
}

/// Two snapshots `interval` apart, and the load between them.
pub fn measure(proc: &Proc, machines: Option<&Path>, interval: Duration) -> io::Result<Load> {
    let earlier = proc.snapshot(machines)?;
    std::thread::sleep(interval);
    let later = proc.snapshot(machines)?;
    Ok(load(&earlier, &later))
}

/// The space of the file system that holds `path`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Disk {
    /// Its size, in MiB.
    pub total_mib: u64,
    /// What an unprivileged user may still write, in MiB.
    pub free_mib: u64,
}

/// [`Disk`] of the file system that holds `path`; `None` where it cannot
/// be asked.
pub fn disk(path: &Path) -> Option<Disk> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    #[allow(
        clippy::useless_conversion,
        reason = "the field types differ between platforms"
    )]
    let (frsize, blocks, avail) = (
        u64::from(stat.f_frsize),
        u64::from(stat.f_blocks),
        u64::from(stat.f_bavail),
    );
    Some(Disk {
        total_mib: blocks.saturating_mul(frsize) >> 20,
        free_mib: avail.saturating_mul(frsize) >> 20,
    })
}

/// The fields of a `/proc/<pid>/stat` line after the command's name, from
/// the state on: the name may hold spaces and parentheses, so the line is
/// split after its last `)`.
pub(crate) fn stat_fields(text: &str) -> Option<Vec<&str>> {
    let (_, rest) = text.rsplit_once(')')?;
    Some(rest.split_whitespace().collect())
}

fn round(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Processors, total and idle ticks from `/proc/stat`.
fn parse_stat(text: &str) -> Option<(u32, u64, u64)> {
    let mut lines = text.lines();
    let first = lines.next()?;
    let mut fields = first.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let values: Vec<u64> = fields.map(|f| f.parse().unwrap_or(0)).collect();
    // user nice system idle iowait irq softirq steal; guest and guest_nice
    // are already counted in user and nice.
    let total = values.iter().take(8).sum();
    let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
    let cpus = text
        .lines()
        .filter(|l| {
            l.strip_prefix("cpu")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .count();
    Some((u32::try_from(cpus).unwrap_or(u32::MAX).max(1), total, idle))
}

fn kib(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn parse_meminfo(text: &str) -> Memory {
    Memory {
        total_kib: kib(text, "MemTotal:"),
        available_kib: kib(text, "MemAvailable:"),
        swap_total_kib: kib(text, "SwapTotal:"),
        swap_free_kib: kib(text, "SwapFree:"),
    }
}

fn parse_pressure(text: &str) -> Option<Pressure> {
    let line = |kind: &str| -> Option<(f64, f64)> {
        let line = text.lines().find(|l| l.starts_with(kind))?;
        let value = |name: &str| {
            line.split_whitespace()
                .find_map(|f| f.strip_prefix(name))
                .and_then(|v| v.parse::<f64>().ok())
        };
        Some((value("avg10=")?, value("avg60=")?))
    };
    let (some_avg10, some_avg60) = line("some ")?;
    let full = line("full ");
    Some(Pressure {
        some_avg10,
        some_avg60,
        full_avg10: full.map(|f| f.0),
        full_avg60: full.map(|f| f.1),
    })
}

/// macOS: the host from Mach's host statistics and `sysctl`, a process
/// from `proc_pid_rusage` (times in nanoseconds, memory its physical
/// footprint) and `proc_pidinfo`.
#[cfg(target_os = "macos")]
#[allow(
    deprecated,
    reason = "libc points Mach's host port and timebase to the mach2 crate; two calls are no reason for a new dependency"
)]
pub(crate) mod darwin {
    use std::io;
    use std::mem::{MaybeUninit, size_of};

    use super::{HostSample, Memory, MemoryLevel, Pressures, ProcessSample};

    /// A `sysctl` value of type `T` by its name.
    fn sysctl<T: Copy>(name: &str) -> Option<T> {
        let name = std::ffi::CString::new(name).ok()?;
        let mut value = MaybeUninit::<T>::zeroed();
        let mut size = size_of::<T>();
        let done = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (done == 0 && size == size_of::<T>()).then(|| unsafe { value.assume_init() })
    }

    pub(crate) fn host() -> io::Result<HostSample> {
        let port = unsafe { libc::mach_host_self() };
        let mut load = MaybeUninit::<libc::host_cpu_load_info>::zeroed();
        let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
        let done = unsafe {
            libc::host_statistics(
                port,
                libc::HOST_CPU_LOAD_INFO,
                load.as_mut_ptr().cast(),
                &mut count,
            )
        };
        if done != 0 {
            return Err(io::Error::other(format!("host_statistics: {done}")));
        }
        let ticks = unsafe { load.assume_init() }.cpu_ticks;
        let tick = |state: libc::c_int| u64::from(ticks[state as usize]);
        let idle = tick(libc::CPU_STATE_IDLE);
        let total = tick(libc::CPU_STATE_USER)
            + tick(libc::CPU_STATE_SYSTEM)
            + tick(libc::CPU_STATE_NICE)
            + idle;
        let cpus = u32::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) })
            .unwrap_or(1)
            .max(1);
        let mut vm = MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let read = unsafe {
            libc::host_statistics64(
                port,
                libc::HOST_VM_INFO64,
                vm.as_mut_ptr().cast(),
                &mut count,
            )
        };
        let page_kib =
            u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(16384) >> 10;
        let total_kib = sysctl::<u64>("hw.memsize").map(|b| b >> 10);
        let available_kib = (read == 0).then(|| {
            let vm = unsafe { vm.assume_init() };
            // free_count holds the speculative pages already (vm_stat
            // prints free_count - speculative_count as "Pages free").
            let pages = u64::from(vm.free_count)
                + u64::from(vm.purgeable_count)
                + u64::from(vm.external_page_count);
            let kib = pages * page_kib;
            total_kib.map_or(kib, |t| kib.min(t))
        });
        let swap = sysctl::<libc::xsw_usage>("vm.swapusage");
        let memory_level =
            sysctl::<libc::c_int>("kern.memorystatus_vm_pressure_level").and_then(level);
        Ok(HostSample {
            cpus,
            cpu_total: total,
            cpu_idle: idle,
            memory: Memory {
                total_kib,
                available_kib,
                swap_total_kib: swap.map(|s| s.xsu_total >> 10),
                swap_free_kib: swap.map(|s| s.xsu_avail >> 10),
            },
            pressure: Pressures::default(),
            memory_level,
        })
    }

    /// `kern.memorystatus_vm_pressure_level` as a level: 1 normal, 2 warn,
    /// 4 critical.
    pub(crate) fn level(value: libc::c_int) -> Option<MemoryLevel> {
        match value {
            1 => Some(MemoryLevel::Normal),
            2 => Some(MemoryLevel::Warn),
            4 => Some(MemoryLevel::Critical),
            _ => None,
        }
    }

    /// When `pid` started, in microseconds since the Unix epoch.
    pub(crate) fn start(pid: u32) -> Option<u64> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if got != size {
            return None;
        }
        let info = unsafe { info.assume_init() };
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    /// The parent of `pid`.
    pub(crate) fn parent(pid: u32) -> Option<u32> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        (got == size).then(|| unsafe { info.assume_init() }.pbi_ppid)
    }

    pub(crate) fn process(pid: u32, start: Option<u64>) -> Option<ProcessSample> {
        if let Some(start) = start
            && self::start(pid)? != start
        {
            return None;
        }
        let cpid = libc::c_int::try_from(pid).ok()?;
        let mut usage = MaybeUninit::<libc::rusage_info_v2>::zeroed();
        let done =
            unsafe { libc::proc_pid_rusage(cpid, libc::RUSAGE_INFO_V2, usage.as_mut_ptr().cast()) };
        if done != 0 {
            return None;
        }
        let usage = unsafe { usage.assume_init() };
        // Mach absolute time; nanoseconds once scaled by the timebase.
        let mut base = libc::mach_timebase_info { numer: 1, denom: 1 };
        unsafe { libc::mach_timebase_info(&mut base) };
        let ns = |t: u64| {
            u64::try_from(u128::from(t) * u128::from(base.numer) / u128::from(base.denom.max(1)))
                .unwrap_or(u64::MAX)
        };
        Some(ProcessSample {
            cpu_ticks: ns(usage.ri_user_time) + ns(usage.ri_system_time),
            rss_kib: Some(usage.ri_phys_footprint >> 10),
            read_bytes: Some(usage.ri_diskio_bytesread),
            write_bytes: Some(usage.ri_diskio_byteswritten),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn this_mac_and_this_process_are_measured() {
            let host = host().unwrap();
            assert!(host.cpus >= 1);
            assert!(host.cpu_total >= host.cpu_idle && host.cpu_total > 0);
            let (total, available) = (
                host.memory.total_kib.unwrap(),
                host.memory.available_kib.unwrap(),
            );
            assert!(available <= total, "{available} of {total}");
            assert!(host.memory_level.is_some());
            let me = std::process::id();
            let started = start(me).unwrap();
            let sample = process(me, Some(started)).unwrap();
            assert!(sample.rss_kib.unwrap() > 0);
            assert!(
                process(me, Some(started + 1)).is_none(),
                "another start is another process"
            );
            assert!(parent(me).is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machines::Helper;

    fn host_files(root: &Path, busy: u64, idle: u64, available_kib: u64) {
        std::fs::create_dir_all(root.join("pressure")).unwrap();
        std::fs::write(
            root.join("stat"),
            format!("cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\ncpu0 0 0 0 0\ncpu1 0 0 0 0\nintr 1\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("meminfo"),
            format!("MemTotal: 8192 kB\nMemFree: 10 kB\nMemAvailable: {available_kib} kB\nSwapTotal: 1024 kB\nSwapFree: 512 kB\n"),
        )
        .unwrap();
        std::fs::write(
            root.join("pressure/memory"),
            "some avg10=6.10 avg60=2.00 avg300=1.00 total=1\nfull avg10=1.30 avg60=0.50 avg300=0.10 total=1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("pressure/cpu"),
            "some avg10=18.20 avg60=9.00 avg300=1.00 total=1\n",
        )
        .unwrap();
    }

    fn process_files(root: &Path, pid: u32, ticks: u64, start: u64, rss: u64, written: u64) {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        // The name holds a space and a parenthesis, as a name may.
        std::fs::write(
            dir.join("stat"),
            format!(
                "{pid} (fire cracker) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 3 0 {start} 0 0\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("status"),
            format!("Name:\tfirecracker\nVmRSS:\t{rss} kB\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("io"),
            format!("read_bytes: 0\nwrite_bytes: {written}\n"),
        )
        .unwrap();
    }

    fn notice(id: &str, pid: u32, start: u64, helper: Option<u32>) -> Notice {
        Notice {
            format: machines::FORMAT.into(),
            id: id.into(),
            backend: BackendId::Firecracker,
            pid,
            pid_start: Some(start),
            started_at_ms: 1,
            machine: Machine {
                cpus: 2,
                memory_mib: 2048,
            },
            dir: PathBuf::from("/runs/x"),
            helpers: helper
                .map(|pid| Helper {
                    role: "egress".into(),
                    pid,
                    pid_start: Some(start),
                })
                .into_iter()
                .collect(),
            owner: Some(Owner::new("room", "workspace", "ws_1")),
            control: None,
        }
    }

    fn sample(proc: &Proc, notices: &[Notice], taken: Instant) -> Snapshot {
        Snapshot {
            taken,
            ticks_per_second: 100,
            host: proc.host().unwrap(),
            machines: notices
                .iter()
                .map(|n| MachineSample {
                    state: None,
                    balloon: None,
                    vmm: proc.process(n.pid, n.pid_start),
                    helpers: n
                        .helpers
                        .iter()
                        .map(|h| proc.process(h.pid, h.pid_start))
                        .collect(),
                    notice: n.clone(),
                })
                .collect(),
        }
    }

    #[test]
    fn two_snapshots_give_the_host_and_each_machine_its_rates() {
        let root = tempfile::tempdir().unwrap();
        let proc = Proc::at(root.path());
        let notices = [notice("a", 10, 500, Some(11)), notice("b", 20, 600, None)];
        let start = Instant::now();
        host_files(root.path(), 100, 100, 4096);
        process_files(root.path(), 10, 1000, 500, 1_000_000, 0);
        process_files(root.path(), 11, 0, 500, 10_000, 0);
        let earlier = sample(&proc, &notices[..1], start);
        // Two seconds later: the host was busy half the time, machine a
        // ran 3 of its 2 × 2 processor-seconds and wrote 2 MiB, b appeared.
        host_files(root.path(), 300, 300, 2048);
        process_files(root.path(), 10, 1300, 500, 1_500_000, 2 << 20);
        process_files(root.path(), 11, 20, 500, 10_000, 0);
        process_files(root.path(), 20, 5, 600, 300, 0);
        let later = sample(&proc, &notices, start + Duration::from_secs(2));
        let load = load(&earlier, &later);
        assert_eq!(load.interval_ms, 2000);
        assert_eq!(load.host.cpus, 2);
        assert_eq!(load.host.cpu_pct, Some(50.0));
        assert_eq!(load.host.memory.available_kib, Some(2048));
        assert_eq!(load.host.memory.swap_used_kib(), Some(512));
        assert_eq!(load.host.pressure.memory.unwrap().full_avg10, Some(1.3));
        assert_eq!(load.host.pressure.cpu.unwrap().full_avg10, None);
        assert!(load.host.pressure.io.is_none(), "no file: absent, never 0");
        let a = &load.machines[0];
        assert_eq!(a.parts[0].cpu_pct, Some(75.0));
        assert_eq!(a.parts[1].cpu_pct, Some(5.0));
        assert_eq!(a.cpu_pct, Some(80.0), "the helper counts with its VM");
        assert_eq!(a.rss_kib, Some(1_510_000));
        assert_eq!(a.write_bps, Some(1 << 20));
        assert_eq!(a.owner.as_ref().unwrap().id, "ws_1");
        let b = &load.machines[1];
        assert_eq!(b.cpu_pct, None, "first seen: no rate yet");
        assert_eq!(b.rss_kib, Some(300));
    }

    #[test]
    fn a_process_that_started_at_another_time_is_not_the_machine() {
        let root = tempfile::tempdir().unwrap();
        process_files(root.path(), 10, 1000, 500, 1, 0);
        let proc = Proc::at(root.path());
        assert!(proc.process(10, Some(500)).is_some());
        assert!(proc.process(10, Some(501)).is_none());
        assert!(proc.process(11, None).is_none());
    }

    #[test]
    fn the_running_test_is_measured_on_linux() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let host = Proc::system().host().unwrap();
        assert!(host.cpus >= 1);
        assert!(host.memory.total_kib.is_some());
        let me = Proc::system()
            .process(
                std::process::id(),
                machines::process_start(std::process::id()),
            )
            .unwrap();
        assert!(me.rss_kib.is_some());
        assert!(disk(Path::new("/")).is_some());
    }
}
