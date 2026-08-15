//! supervisor - test supervisor: run a test command, watch its output for
//! the test lifecycle markers, keep per-test logs/status/duration, and
//! enforce timeouts with escalation (marker injection -> SIGTERM ->
//! SIGKILL).
//!
//! Faithful port of lib/supervisor.c - same CLI, same on-disk layout,
//! same exit-code semantics. The only intended difference is the
//! implementation language; the C version is the oracle for the
//! differential tests in tests/supervisor/.
//!
//! Signal-handler discipline mirrors the C: handlers use only
//! async-signal-safe operations (write, kill, alarm, _exit) plus atomic
//! loads/stores of the shared state.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::io::FromRawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU64, Ordering};

use libc::{alarm, c_char, c_int, c_uint, kill, pid_t};

static CHILD: AtomicI32 = AtomicI32::new(0);
static CHILDFD: AtomicI32 = AtomicI32::new(-1);
static TIMEOUT_STAGE: AtomicI32 = AtomicI32::new(0);
static TIMEOUT: AtomicU64 = AtomicU64::new(0);
static CURRENT_TEST: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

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

fn handler_write(fd: c_int, buf: &[u8]) {
    unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
}

extern "C" fn term_handler(sig: c_int) {
    let mut buf = [0u8; 64];
    let len = unsafe {
        libc::snprintf(
            buf.as_mut_ptr() as *mut c_char,
            buf.len(),
            b"caught signal %i, exiting\n\0".as_ptr() as *const c_char,
            sig,
        )
    };
    if len > 0 {
        handler_write(libc::STDERR_FILENO, &buf[..len as usize]);
    }
    unsafe {
        kill(CHILD.load(Ordering::Relaxed), libc::SIGTERM);
        libc::_exit(1);
    }
}

extern "C" fn child_handler(_sig: c_int) {
    // The child exited early - treat it as a test failure:
    unsafe { libc::_exit(1) };
}

// Timeout handling escalates: the first alarm injects the FAILED TIMEOUT
// marker into the guest console - a live guest echoes it back through the
// output stream, landing it in the logs in order, where the -S/-F exit
// logic sees it. But a wedged guest echoes nothing, so give the echo a
// grace period, then SIGTERM the child (the preemptively written
// "TEST FAILED" status stands and SIGCHLD ends the supervisor), then
// SIGKILL if even that doesn't stick.
extern "C" fn alarm_handler(_sig: c_int) {
    let test = CURRENT_TEST.load(Ordering::Relaxed);
    let timeout = TIMEOUT.load(Ordering::Relaxed);

    let mut buf = [0u8; 256];
    let len = unsafe {
        if test.is_null() {
            libc::snprintf(
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
                b"========= FAILED TIMEOUT (no test) in %lus\n\0".as_ptr() as *const c_char,
                timeout,
            )
        } else {
            libc::snprintf(
                buf.as_mut_ptr() as *mut c_char,
                buf.len(),
                b"========= FAILED TIMEOUT %s in %lus\n\0".as_ptr() as *const c_char,
                test,
                timeout,
            )
        }
    };
    let len = len.max(0) as usize;
    let stage = TIMEOUT_STAGE.fetch_add(1, Ordering::Relaxed);
    let child = CHILD.load(Ordering::Relaxed);
    let childfd = CHILDFD.load(Ordering::Relaxed);

    match stage {
        0 => {
            let w = unsafe { libc::write(childfd, buf.as_ptr() as *const libc::c_void, len) };
            if w == len as isize {
                unsafe { libc::alarm(30) };
                return;
            }
            // Console not even accepting input: skip straight to kill.
            // Fallthrough to stage 1.
        }
        1 => {
            handler_write(libc::STDERR_FILENO, &buf[..len]);
            handler_write(
                libc::STDERR_FILENO,
                b"guest did not echo timeout marker, killing it\n",
            );
            unsafe {
                kill(child, libc::SIGTERM);
                libc::alarm(10);
            }
        }
        _ => {
            handler_write(
                libc::STDERR_FILENO,
                b"child ignored SIGTERM, sending SIGKILL\n",
            );
            unsafe {
                kill(child, libc::SIGKILL);
                libc::alarm(10);
            }
        }
    }
}

fn set_timeout(new_timeout: u64) {
    TIMEOUT_STAGE.store(0, Ordering::Relaxed);
    TIMEOUT.store(new_timeout, Ordering::Relaxed);
    unsafe { libc::alarm(new_timeout as c_uint) };
}

fn set_current_test(name: Option<String>) {
    let old = match name {
        Some(n) => {
            let c = CString::new(n.into_bytes()).unwrap();
            CURRENT_TEST.swap(c.into_raw(), Ordering::Relaxed)
        }
        None => CURRENT_TEST.swap(std::ptr::null_mut(), Ordering::Relaxed),
    };
    if !old.is_null() {
        unsafe { drop(CString::from_raw(old)) };
    }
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
        File::create(&path).unwrap_or_else(|_| die(&format!("error opening {path}: {}", errno_msg())))
    }

    fn write_test_file(&self, fname: &str, contents: &str) {
        let mut f = self.test_file_open(fname);
        f.write_all(contents.as_bytes()).unwrap();
        // dropped: closed, like the C's fclose
    }

    fn test_start(&mut self, new_test: String, now: u64) {
        set_current_test(Some(new_test.clone()));
        self.current_test = Some(new_test);
        self.current_test_start = now;
        self.current_test_log = Some(self.test_file_open("log"));

        self.write_test_file("status", "TEST FAILED\n");

        set_timeout(self.default_timeout);
    }

    fn test_end(&mut self, now: u64) {
        self.write_test_file("duration", &format!("{}", now - self.current_test_start));

        self.current_test_log = None; // closed
        set_timeout(self.default_timeout);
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

fn install_handler(sig: c_int, handler: extern "C" fn(c_int)) {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
            die(&format!("sigaction error for signal {sig}: {}", errno_msg()));
        }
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
            args.next().unwrap_or_else(|| die(&format!("option {name} requires an argument")))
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

    for sig in [
        libc::SIGTERM,
        libc::SIGINT,
        libc::SIGHUP,
        libc::SIGPIPE,
        libc::SIGUSR1,
        libc::SIGUSR2,
    ] {
        install_handler(sig, term_handler);
    }

    // Child setup: stdout and stderr both into one pipe; stdin /dev/null.
    // The parent keeps the pipe's write end (nonblocking) so the alarm
    // handler can inject the timeout marker into the child's stream.
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        die(&format!("error creating pipe: {}", errno_msg()));
    }
    let child_out = unsafe { Stdio::from_raw_fd(libc::dup(fds[1])) };
    let child_err = unsafe { Stdio::from_raw_fd(libc::dup(fds[1])) };
    let read = unsafe { File::from_raw_fd(fds[0]) };

    let child = Command::new(cmd0)
        .args(&child_cmd[1..])
        .stdin(Stdio::null())
        .stdout(child_out)
        .stderr(child_err)
        .spawn()
        .unwrap_or_else(|e| die(&format!("error execing {cmd0}: {e}")));

    CHILD.store(child.id() as pid_t, Ordering::Relaxed);
    CHILDFD.store(fds[1], Ordering::Relaxed);

    // A wedged guest can leave the console pipe full, and a blocking write
    // would hang the handler before it can escalate to killing the child.
    if unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
        die(&format!("fcntl error: {}", errno_msg()));
    }

    let full_log_path = format!("{logdir}/{full_log}");
    let mut full = File::create(&full_log_path)
        .unwrap_or_else(|e| die(&format!("error opening {full_log_path}: {e}")));

    install_handler(libc::SIGCHLD, child_handler);
    install_handler(libc::SIGALRM, alarm_handler);

    let start = std::time::Instant::now();
    set_timeout(default_timeout);

    let mut sup = Supervisor {
        logdir,
        test_basename,
        default_timeout,
        current_test: None,
        current_test_start: 0,
        current_test_log: None,
    };

    let mut ret: i32 = 1;
    let mut reader = BufReader::new(read);
    let mut line = String::new();

    'run: loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                break 'run; // EOF: child gone
            }
            Ok(_) => {}

            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => die(&format!("error reading child output: {e}")),
        }

        let now = start.elapsed().as_secs();
        let line = strim(&line).to_string();

        let output = format!("{:05} {line}\n", now);

        if let Some(w) = line.strip_prefix("WATCHDOG ") {
            set_timeout(atol(w));
        }

        let new_test = test_is_starting(&line);

        // If a test is starting, close the log file for the previous test:
        if sup.current_test.is_some() && new_test.is_some() {
            sup.test_end(now);
        }
        if let Some(nt) = new_test {
            sup.test_start(nt, now);
        }

        sup.echo(&output, &mut full);

        if sup.current_test.is_some() && test_is_ending(&line) {
            sup.write_test_file("status", &format!("{line}\n"));
            sup.test_end(now);
        }

        if exit_on_failure && line.starts_with("TEST FAILED") {
            break 'run;
        }
        if exit_on_failure && line.contains("FAILED TIMEOUT") {
            break 'run;
        }
        if exit_on_success && line.starts_with("TEST SUCCESS") {
            ret = 0;
            break 'run;
        }

        // BUG: / kernel BUG at indicates a real fault; arm a short
        // post-mortem alarm so the supervisor doesn't sit on a wedged
        // kernel. Match the colon explicitly so this doesn't fire on
        // benign substrings like "DEBUG BUILD" / "DEBUG_INFO".
        if exit_on_failure
            && (line.contains("Kernel panic") || line.contains("BUG:") || line.contains("kernel BUG at"))
        {
            unsafe { libc::alarm(5) };
        }
    }

    unsafe { kill(CHILD.load(Ordering::Relaxed), libc::SIGTERM) };
    std::process::exit(ret);
}
