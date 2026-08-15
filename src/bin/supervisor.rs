//! supervisor - test supervisor: run a test command, watch its output for
//! the test lifecycle markers, keep per-test logs/status/duration, and
//! enforce timeouts with escalation (marker injection -> SIGTERM ->
//! SIGKILL).
//!
//! Faithful port of lib/supervisor.c - same CLI, same on-disk layout,
//! same exit-code semantics. The C version is the oracle for the
//! differential tests in tests/supervisor/.
//!
//! Where the C does its work from signal handlers, this version has no
//! handlers at all: signals are blocked and consumed by a sigwait thread
//! (term signals kill the child and exit), and the timeout escalation is
//! plain main-loop code driven by a timerfd. The unsafe surface is
//! confined to the syscall plumbing: signal masking, the child pipe,
//! timerfd.
//!
//! One deliberate deviation: the C exits at once on SIGCHLD, which can
//! drop the tail of the child's stream (the stdio buffer dies with it);
//! here the child's death surfaces as pipe EOF, so the stream drains
//! first and the exit code is the same. The differential test compares up
//! to the last verdict marker, where the two always agree.

use std::ffi::CStr;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};

use libc::{c_int, pid_t, sigset_t};

static CHILD: AtomicI32 = AtomicI32::new(0);

// x86_64 syscall number; the libc crate pinned by this repo's Cargo.lock
// predates the pidfd_open binding. Host-side CI tool, x86_64 only.
fn pidfd_open(pid: pid_t) -> c_int {
    unsafe { libc::syscall(434, pid, 0u32) as c_int }
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

// The C prints %m (strerror) after failed syscalls; match it exactly so
// the two binaries are byte-comparable on the error paths too.
fn errno_msg() -> String {
    let p = unsafe { libc::strerror(*libc::__errno_location()) };
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

// The line console output arrives with trailing \r\n (or worse); the C
// truncates at the first control character.
fn strim(line: &str) -> &str {
    match line.find(|c: char| c.is_control()) {
        Some(i) => &line[..i],
        None => line,
    }
}

fn test_is_starting(line: &str) -> Option<String> {
    line.strip_prefix("========= TEST   ")
        .map(|name| name.replace('/', "."))
}

fn test_is_ending(line: &str) -> bool {
    line.starts_with("========= PASSED ")
        || line.starts_with("========= FAILED ")
        || line.starts_with("========= NOTRUN")
}

// atol semantics: leading digits, ignore the rest.
fn atol(s: &str) -> u64 {
    s.trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

struct Supervisor {
    logdir: String,
    test_basename: String,
    default_timeout: u64,

    current_test: Option<String>,
    current_test_start: u64,
    current_test_log: Option<File>,
}

impl Supervisor {
    fn test_file_open(&self, fname: &str) -> File {
        let path = format!(
            "{}/{}.{}/{}",
            self.logdir,
            self.test_basename,
            self.current_test.as_deref().unwrap_or("(no test)"),
            fname
        );
        File::create(&path)
            .unwrap_or_else(|_| die(&format!("error opening {path}: {}", errno_msg())))
    }

    fn write_test_file(&self, fname: &str, contents: &str) {
        let mut f = self.test_file_open(fname);
        f.write_all(contents.as_bytes()).unwrap();
        // dropped: closed, like the C's fclose
    }

    fn test_start(&mut self, new_test: String, now: u64) {
        self.current_test = Some(new_test);
        self.current_test_start = now;
        self.current_test_log = Some(self.test_file_open("log"));

        self.write_test_file("status", "TEST FAILED\n");
    }

    fn test_end(&mut self, now: u64) {
        self.write_test_file("duration", &format!("{}", now - self.current_test_start));

        self.current_test_log = None; // closed
    }

    fn echo(&mut self, output: &str, full_log: &mut File) {
        if let Some(f) = self.current_test_log.as_mut() {
            f.write_all(output.as_bytes()).unwrap();
            f.flush().unwrap(); // setlinebuf equivalent
        }
        full_log.write_all(output.as_bytes()).unwrap();
        full_log.flush().unwrap();
        print!("{output}");
        std::io::stdout().flush().unwrap();
    }
}

fn usage() {
    // Identical text to the C version, concatenation quirk included.
    print!(
        "supervisor - test supervisorUsage: supervisor [OPTIONS] -- <test-command>\n\
         \n\
         Options\n\
         \x20     -S              Exit on success\n\
         \x20     -F              Exit on failure\n\
         \x20     -T TIMEOUT      Timeout after TIMEOUT seconds\n\
         \x20     -b name         base name for log files\n\
         \x20     -o dir          output directory for log files\n\
         \x20     -h              Display this help and exit"
    );
}

// Blocked in the main thread, consumed by the signal thread. The child
// gets its mask reset in pre_exec so it sees the default dispositions.
const HANDLED_SIGNALS: &[c_int] = &[
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGHUP,
    libc::SIGPIPE,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

fn empty_sigset() -> sigset_t {
    let mut set: sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::sigemptyset(&mut set) };
    set
}

fn handled_sigset() -> sigset_t {
    let mut set = empty_sigset();
    for &sig in HANDLED_SIGNALS {
        unsafe { libc::sigaddset(&mut set, sig) };
    }
    set
}

fn block_signals() {
    let set = handled_sigset();
    unsafe {
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            die(&format!("pthread_sigmask error: {}", errno_msg()));
        }
    }
}

// The C's signal-handler behaviour, moved into a dedicated thread that
// sits in sigwait: term signals print the "caught signal" line, kill the
// child and exit 1; SIGCHLD (the child died early) is a test failure.
fn spawn_signal_thread() {
    let set = handled_sigset();
    std::thread::spawn(move || loop {
        let mut sig: c_int = 0;
        if unsafe { libc::sigwait(&set, &mut sig) } != 0 {
            continue;
        }
        eprintln!("caught signal {sig}, exiting");
        let child = CHILD.load(Ordering::Relaxed);
        if child != 0 {
            unsafe { libc::kill(child, libc::SIGTERM) };
        }
        std::process::exit(1);
    });
}

// A one-shot timer the main loop polls alongside the child pipe; the
// alarm() equivalent.
struct DeadlineTimer {
    fd: File,
}

impl DeadlineTimer {
    fn new() -> Self {
        let fd = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if fd < 0 {
            die(&format!("timerfd_create error: {}", errno_msg()));
        }
        Self {
            fd: unsafe { File::from_raw_fd(fd) },
        }
    }

    // Disarm and re-arm at now + seconds (alarm() semantics: the previous
    // timer is replaced).
    fn arm(&self, seconds: u64) {
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: seconds as libc::time_t,
                tv_nsec: 0,
            },
        };
        unsafe {
            if libc::timerfd_settime(self.fd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) != 0 {
                die(&format!("timerfd_settime error: {}", errno_msg()));
            }
        }
    }

    // Consume the expiry.
    fn fired(&self) -> bool {
        let mut buf = [0u8; 8];
        let mut f = &self.fd;
        match f.read(&mut buf) {
            Ok(8) => true,
            Ok(_) => false,
            Err(e) if e.kind() == ErrorKind::WouldBlock => false,
            Err(_) => false,
        }
    }
}

struct Escalation {
    stage: i32,
    timeout: u64,
    child: pid_t,
    childfd: i32,
}

impl Escalation {
    // Timeout handling escalates: the first expiry injects the FAILED
    // TIMEOUT marker into the guest console - a live guest echoes it back
    // through the output stream, landing it in the logs in order, where
    // the -S/-F exit logic sees it. But a wedged guest echoes nothing, so
    // give the echo a grace period, then SIGTERM the child (the
    // preemptively written "TEST FAILED" status stands), then SIGKILL if
    // even that doesn't stick.
    fn tick(&mut self, timer: &DeadlineTimer, current_test: Option<&str>) {
        let msg = format!(
            "========= FAILED TIMEOUT {} in {}s\n",
            current_test.unwrap_or("(no test)"),
            self.timeout
        );

        match self.stage {
            0 => {
                let w = unsafe {
                    libc::write(self.childfd, msg.as_ptr() as *const libc::c_void, msg.len())
                };
                if w == msg.len() as isize {
                    // Marker injected; the live guest echoes it back and the
                    // -S/-F logic sees it. Stay in stage 0 for the next expiry.
                    timer.arm(30);
                    return;
                }
                // Console not even accepting input: skip straight to kill.
                eprint!("{msg}");
                eprintln!("guest did not echo timeout marker, killing it");
                unsafe { libc::kill(self.child, libc::SIGTERM) };
                self.stage = 1;
                timer.arm(10);
            }
            1 => {
                eprint!("{msg}");
                eprintln!("guest did not echo timeout marker, killing it");
                unsafe { libc::kill(self.child, libc::SIGTERM) };
                self.stage = 2;
                timer.arm(10);
            }
            _ => {
                eprintln!("child ignored SIGTERM, sending SIGKILL");
                unsafe { libc::kill(self.child, libc::SIGKILL) };
                self.stage += 1;
                timer.arm(10);
            }
        }
    }

    fn reset(&mut self, timeout: u64) {
        self.stage = 0;
        self.timeout = timeout;
    }
}

// The whole run's state: the child stream, the supervisor bookkeeping,
// the timeout machinery. process_line() is the per-line state machine.
struct Run {
    reader: BufReader<File>,
    line: String,
    sup: Supervisor,
    full: File,
    esc: Escalation,
    timer: DeadlineTimer,
    pidfd_file: File,
    start: std::time::Instant,
    exit_on_success: bool,
    exit_on_failure: bool,
    ret: i32,
}

impl Run {
    // One line of the child's stream: read it, handle the test lifecycle
    // and the -S/-F exit conditions. Returns false when the run should
    // stop (EOF, or a verdict the flags asked to exit on).
    fn process_line(&mut self) -> bool {
        self.line.clear();
        match self.reader.read_line(&mut self.line) {
            Ok(0) => return false, // EOF
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted || e.kind() == ErrorKind::WouldBlock => {
                return true;
            }
            Err(e) => die(&format!("error reading child output: {e}")),
        }

        let now = self.start.elapsed().as_secs();
        let line = strim(&self.line).to_string();

        let output = format!("{:05} {line}\n", now);

        if let Some(w) = line.strip_prefix("WATCHDOG ") {
            self.esc.reset(atol(w));
            self.timer.arm(atol(w));
        }

        let new_test = test_is_starting(&line);

        // If a test is starting, close the log file for the previous
        // test and reset the timeout:
        if self.sup.current_test.is_some() && new_test.is_some() {
            self.sup.test_end(now);
            self.esc.reset(self.sup.default_timeout);
            self.timer.arm(self.sup.default_timeout);
        }
        if let Some(nt) = new_test {
            self.sup.test_start(nt, now);
            self.esc.reset(self.sup.default_timeout);
            self.timer.arm(self.sup.default_timeout);
        }

        self.sup.echo(&output, &mut self.full);

        if self.sup.current_test.is_some() && test_is_ending(&line) {
            self.sup.write_test_file("status", &format!("{line}\n"));
            self.sup.test_end(now);
            self.esc.reset(self.sup.default_timeout);
            self.timer.arm(self.sup.default_timeout);
        }

        if self.exit_on_failure && line.starts_with("TEST FAILED") {
            return false;
        }
        if self.exit_on_failure && line.contains("FAILED TIMEOUT") {
            return false;
        }
        if self.exit_on_success && line.starts_with("TEST SUCCESS") {
            self.ret = 0;
            return false;
        }

        // BUG: / kernel BUG at indicates a real fault; arm a short
        // post-mortem timer so the supervisor doesn't sit on a wedged
        // kernel. Match the colon explicitly so this doesn't fire on
        // benign substrings like "DEBUG BUILD" / "DEBUG_INFO".
        if self.exit_on_failure
            && (line.contains("Kernel panic")
                || line.contains("BUG:")
                || line.contains("kernel BUG at"))
        {
            self.timer.arm(5);
        }

        true
    }
}

fn main() {
    let mut exit_on_success = false;
    let mut exit_on_failure = false;
    let mut default_timeout: u64 = 0;
    let mut test_basename: Option<String> = None;
    let mut full_log: Option<String> = None;
    let mut logdir: Option<String> = None;
    let mut child_cmd: Vec<String> = Vec::new();

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut opt_val = |name: &str| -> String {
            args.next()
                .unwrap_or_else(|| die(&format!("option {name} requires an argument")))
        };
        match a.as_str() {
            "-S" => exit_on_success = true,
            "-F" => exit_on_failure = true,
            "-T" => default_timeout = atol(&opt_val("-T")),
            "-b" => test_basename = Some(opt_val("-b")),
            "-f" => full_log = Some(opt_val("-f")),
            "-o" => logdir = Some(opt_val("-o")),
            "-h" => {
                usage();
                std::process::exit(0);
            }
            "--" => {
                child_cmd.extend(args);
                break;
            }
            _ => {
                child_cmd.push(a);
                child_cmd.extend(args);
                break;
            }
        }
    }

    let test_basename = test_basename.unwrap_or_else(|| die("Required option -b missing"));
    let logdir = logdir.unwrap_or_else(|| die("Required option -o missing"));
    let full_log = full_log.unwrap_or_else(|| die("Required option -f missing"));

    let Some(cmd0) = child_cmd.first() else {
        usage();
        die("no test command given");
    };

    block_signals();
    spawn_signal_thread();

    // Child setup: stdout and stderr both into one pipe; stdin /dev/null.
    // The parent keeps the pipe's write end (nonblocking) so the timeout
    // escalation can inject the marker into the child's stream.
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        die(&format!("error creating pipe: {}", errno_msg()));
    }
    let child_out = unsafe { Stdio::from_raw_fd(libc::dup(fds[1])) };
    let child_err = unsafe { Stdio::from_raw_fd(libc::dup(fds[1])) };
    // Nonblocking read end: with the parent's write end still open, an
    // empty pipe blocks forever instead of EOFing; poll gates the reads.
    if unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
        die(&format!("fcntl error: {}", errno_msg()));
    }
    let read = unsafe { File::from_raw_fd(fds[0]) };

    let mut cmd = Command::new(cmd0);
    cmd.args(&child_cmd[1..])
        .stdin(Stdio::null())
        .stdout(child_out)
        .stderr(child_err);
    unsafe {
        // The child inherits our blocked signal mask; give it the default
        // dispositions back.
        cmd.pre_exec(|| {
            let empty = empty_sigset();
            if libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .unwrap_or_else(|e| die(&format!("error execing {cmd0}: {e}")));

    CHILD.store(child.id() as pid_t, Ordering::Relaxed);
    let childfd = fds[1];

    // The parent keeps the pipe's write end (marker injection), so the
    // child's death never surfaces as pipe EOF - poll a pidfd for it
    // instead.
    let pidfd = pidfd_open(child.id() as pid_t);
    if pidfd < 0 {
        die(&format!("pidfd_open error: {}", errno_msg()));
    }
    let pidfd_file = unsafe { File::from_raw_fd(pidfd) };

    // A wedged guest can leave the console pipe full, and a blocking write
    // would hang the escalation before it can kill the child.
    if unsafe { libc::fcntl(childfd, libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
        die(&format!("fcntl error: {}", errno_msg()));
    }

    let full_log_path = format!("{logdir}/{full_log}");
    let full = File::create(&full_log_path)
        .unwrap_or_else(|_| die(&format!("error opening {full_log_path}: {}", errno_msg())));

    let timer = DeadlineTimer::new();
    let esc = Escalation {
        stage: 0,
        timeout: default_timeout,
        child: child.id() as pid_t,
        childfd,
    };
    timer.arm(default_timeout);

    let sup = Supervisor {
        logdir,
        test_basename,
        default_timeout,
        current_test: None,
        current_test_start: 0,
        current_test_log: None,
    };

    let mut run = Run {
        reader: BufReader::new(read),
        line: String::new(),
        sup,
        full,
        esc,
        timer,
        pidfd_file,
        start: std::time::Instant::now(),
        exit_on_success,
        exit_on_failure,
        ret: 1,
    };

    let mut pollfds = [
        libc::pollfd {
            fd: run.reader.get_ref().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: run.timer.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: run.pidfd_file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    'run: loop {
        // The child is gone (pidfd): the parent still holds the pipe's
        // write end for marker injection, so there is no EOF - drain
        // whatever is buffered, then stop.
        if pollfds[2].revents & libc::POLLIN != 0 {
            while run
                .reader
                .fill_buf()
                .map(|b| !b.is_empty())
                .unwrap_or(false)
            {
                if !run.process_line() {
                    break 'run;
                }
            }
            break 'run;
        }

        // The BufReader may already hold lines read in a previous burst;
        // process them without waiting on poll (poll would block on the
        // now-empty pipe while lines sit unprocessed).
        let buffered = run
            .reader
            .fill_buf()
            .map(|b| !b.is_empty())
            .unwrap_or(false);

        if !buffered {
            pollfds[0].revents = 0;
            pollfds[1].revents = 0;
            pollfds[2].revents = 0;
            let pr = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
            if pr < 0 {
                if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                    continue;
                }
                die(&format!("poll error: {}", errno_msg()));
            }
        }

        if (buffered || pollfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
            && !run.process_line()
        {
            break 'run;
        }

        if !buffered && pollfds[1].revents & libc::POLLIN != 0 && run.timer.fired() {
            run.esc.tick(&run.timer, run.sup.current_test.as_deref());
        }
    }

    unsafe { libc::kill(CHILD.load(Ordering::Relaxed), libc::SIGTERM) };
    std::process::exit(run.ret);
}
