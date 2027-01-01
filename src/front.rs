//! Which program reads what is typed into the terminal in focus?
//!
//! A terminal says of itself only that it is one. In a shell, in vim or over
//! ssh every letter has to stay as it is; at the prompt of an agent (Claude
//! Code) one writes sentences. So the names of programs are looked at, and
//! nothing else: the compositor tells the process of the window in focus, the
//! kernel which program has that terminal. What the terminal shows is never
//! read, and no name is logged.
//!
//! Whatever is not clear counts as "not an agent".

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Programs whose prompt is for sentences. Each has to take a DEL and letters
/// in one piece (Claude Code 2.1.355: yes), see submission.rs.
const AGENTS: &[&str] = &["claude"];
/// The terminals that pass a text on as it is, DEL included (foot 1.28, ime.c)
const TERMINALS: &[&str] = &["foot", "footclient"];
/// They run a script: its name is the next word
const RUNNERS: &[&str] = &["node", "bun", "deno"];

const COMPOSITOR_ANSWERS: Duration = Duration::from_millis(40);
const TMUX_ANSWERS: Duration = Duration::from_millis(80);
/// Typing on without a pause, tmux shows the same pane
const SAME_PANE: Duration = Duration::from_millis(700);
const ASK_AGAIN: Duration = Duration::from_millis(500);

/// One run of a program (a process number comes again, its start does not)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Who { pid: i32, start: u64 }

#[cfg(test)]
impl Who { pub fn test(pid: i32) -> Who { Who { pid, start: 0 } } }

#[derive(Default)]
pub struct Front {
    /// The text field the window was looked up for
    field: Option<u32>,
    window: Option<i32>,
    asked: Option<Instant>,
    /// The first process of the pane tmux shows, and when it was last used
    pane: Option<(Instant, i32)>,
}

impl Front {
    /// The agent in front in the terminal in focus
    pub fn agent(&mut self, field: u32) -> Option<Who> {
        if self.field != Some(field) { *self = Front { field: Some(field), ..Front::default() }; }
        if self.window.is_none() {
            if self.asked.map(|t| t.elapsed() < ASK_AGAIN).unwrap_or(false) { return None; }
            self.asked = Some(Instant::now());
            self.window = window_in_focus().filter(|p| name_of(*p).map(|n| TERMINALS.contains(&n.as_str())).unwrap_or(false));
        }
        let first = one_of(children(self.window?))?;
        let front = in_front(first)?;
        let front = if name_of(front).map(|n| n.starts_with("tmux")).unwrap_or(false) { in_front(self.pane(front)?)? } else { front };
        if is_agent(front) { Stat::of(front).map(|s| Who { pid: front, start: s.start }) } else { None }
    }

    /// Another pane may be in front from here on (a key with Ctrl)
    pub fn look_anew(&mut self) { self.pane = None; }

    fn pane(&mut self, client: i32) -> Option<i32> {
        if let Some((_, pane)) = self.pane.filter(|(at, _)| at.elapsed() < SAME_PANE) {
            self.pane = Some((Instant::now(), pane));
            return Some(pane);
        }
        self.pane = tmux_pane(client).map(|p| (Instant::now(), p));
        self.pane.map(|p| p.1)
    }
}

/// A server has several windows in one process: which is in focus is not known
fn one_of(all: Vec<i32>) -> Option<i32> {
    let mut with_tty = all.into_iter().filter(|p| Stat::of(*p).map(|s| s.tty != 0).unwrap_or(false));
    with_tty.next().filter(|_| with_tty.next().is_none())
}

fn window_in_focus() -> Option<i32> {
    let run = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("hypr");
    let dir = match std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
        Some(s) => run.join(s),
        None => {
            let mut all = std::fs::read_dir(run).ok()?.flatten().map(|d| d.path());
            all.next().filter(|_| all.next().is_none())?
        },
    };
    let mut s = UnixStream::connect(dir.join(".socket.sock")).ok()?;
    s.set_read_timeout(Some(COMPOSITOR_ANSWERS)).ok()?;
    s.set_write_timeout(Some(COMPOSITOR_ANSWERS)).ok()?;
    s.write_all(b"j/activewindow").ok()?;
    let mut answer = Vec::new();
    s.take(64 * 1024).read_to_end(&mut answer).ok()?;
    pid_in(&String::from_utf8_lossy(&answer))
}

/// `"pid": 123` at the start of a line. A title cannot fake one: in it, a
/// quote and a line break are escaped.
fn pid_in(answer: &str) -> Option<i32> {
    answer.lines().filter_map(|l| l.trim_start().strip_prefix("\"pid\":")).next()?.trim().trim_end_matches(',').parse().ok()
}

#[derive(Debug, PartialEq)]
struct Stat { group: i32, tty: i32, tty_group: i32, start: u64 }

impl Stat {
    fn of(pid: i32) -> Option<Stat> { Stat::parse(&std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?) }

    /// The name stands in brackets and may hold any sign, also ")"
    fn parse(line: &str) -> Option<Stat> {
        let f: Vec<&str> = line[line.rfind(')')? + 1..].split_whitespace().collect();
        Some(Stat { group: f.get(2)?.parse().ok()?, tty: f.get(4)?.parse().ok()?, tty_group: f.get(5)?.parse().ok()?, start: f.get(19)?.parse().ok()? })
    }
}

fn children(pid: i32) -> Vec<i32> {
    let tasks = match std::fs::read_dir(format!("/proc/{}/task", pid)) { Ok(t) => t, Err(_) => return Vec::new() };
    tasks.flatten().filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|c| c.split_whitespace().filter_map(|p| p.parse().ok()).collect::<Vec<i32>>()).collect()
}

/// The program that has the terminal of `first` (its shell, or itself). One it
/// has started to use the same terminal is in front of it: an editor, or the
/// program behind a script.
fn in_front(first: i32) -> Option<i32> {
    let first = Stat::of(first)?;
    let mut front = first.tty_group;
    if front <= 0 { return None; }
    let keys = |p: i32| std::fs::read_link(format!("/proc/{}/fd/0", p)).ok().filter(|l| l.starts_with("/dev/"));
    let terminal = keys(front)?;
    for _ in 0..6 {
        let next = children(front).into_iter().find(|p| {
            Stat::of(*p).map(|s| s.tty == first.tty && s.group == first.tty_group).unwrap_or(false) && keys(*p).as_ref() == Some(&terminal)
        });
        match next { Some(p) => front = p, None => return Some(front) }
    }
    None
}

fn name_of(pid: i32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{}/comm", pid)).ok().map(|n| n.trim_end().to_string())
}

fn is_agent(pid: i32) -> bool {
    let words = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
    let words: Vec<String> = words.split(|b| *b == 0).take(2).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
    names_an_agent(&words)
}

/// `words`: the first two of the command line. (Not the name of the process:
/// `claude` could be the first word of anything.)
fn names_an_agent(words: &[String]) -> bool {
    let base = |w: &String| w.rsplit('/').next().unwrap_or("").to_string();
    let named = |w: &String| AGENTS.contains(&base(w).as_str()) || w.contains("/claude-code/");
    match words.first() {
        Some(w) if RUNNERS.contains(&base(w).as_str()) => words.get(1).map(named).unwrap_or(false),
        Some(w) => named(w),
        None => false,
    }
}

/// The first process of the pane this client of tmux shows
fn tmux_pane(client: i32) -> Option<i32> {
    use std::process::{Command, Stdio};
    let words = std::fs::read(format!("/proc/{}/cmdline", client)).ok()?;
    let mut p = Command::new("tmux").args(which_server(&words)).args(["list-clients", "-F", "#{client_pid} #{pane_pid} #{pane_in_mode}"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let since = Instant::now();
    let ended = loop {
        match p.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) if since.elapsed() < TMUX_ANSWERS => std::thread::sleep(Duration::from_millis(1)),
            _ => { let _ = p.kill(); let _ = p.wait(); break false; },
        }
    };
    if !ended { return None; }
    let mut out = String::new();
    p.stdout.take()?.read_to_string(&mut out).ok()?;
    pane_of(&out, client)
}

/// "-L name" or "-S path" of its command line, if it has one
fn which_server(cmdline: &[u8]) -> Vec<String> {
    let words: Vec<String> = cmdline.split(|b| *b == 0).skip(1).take(6).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
    words.iter().position(|w| w == "-L" || w == "-S")
        .and_then(|i| words.get(i..i + 2)).map(|w| w.to_vec()).unwrap_or_default()
}

/// None while the pane is being scrolled: the keys are for tmux then
fn pane_of(list: &str, client: i32) -> Option<i32> {
    list.lines().map(|l| l.split(' ').collect::<Vec<_>>())
        .find(|l| l.len() == 3 && l[0].parse() == Ok(client))
        .filter(|l| l[2] == "0" || l[2].is_empty()).and_then(|l| l[1].parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_kernel_and_the_compositor_say() {
        assert_eq!(Stat::parse("12 (a) b) c) S 10 11 12 34816 13 4194304 1 2 3 4 5 6 7 8 20 0 1 0 9876 1 2"),
            Some(Stat { group: 11, tty: 34816, tty_group: 13, start: 9876 }));
        assert_eq!(Stat::parse(""), None);
        assert_eq!(pid_in("{\n    \"class\": \"foot\",\n    \"title\": \"\\\"pid\\\": 7,\",\n    \"pid\": 4711,\n"), Some(4711));
        assert_eq!(pid_in("{}"), None);
        assert_eq!(pane_of("7 100 0\n8 200 0\n", 8), Some(200));
        assert_eq!(pane_of("7 100 1\n", 7), None, "scrolling");
        assert_eq!(pane_of("7 100 0\n", 9), None);
        assert_eq!(which_server(b"tmux\0-L\0work\0-f\0/dev/null\0new\0"), ["-L", "work"]);
        assert!(which_server(b"tmux\0attach\0").is_empty() && which_server(b"tmux").is_empty() && which_server(b"tmux\0-L").is_empty());
    }

    #[test]
    fn names() {
        let is = |w: &[&str]| names_an_agent(&w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        for yes in [&["claude"][..], &["/usr/lib/claude-code/claude", "--continue"], &["node", "/usr/bin/claude"],
            &["/usr/bin/node", "/x/node_modules/@anthropic-ai/claude-code/cli.js"]] { assert!(is(yes), "{:?}", yes); }
        for no in [&["bash"][..], &["vim", "claude"], &["ssh", "box", "claude"], &["less", "/x/claude"], &["node", "server.js"], &["cat"], &["python3", "claude"], &["claude.md"], &[""], &[]] { assert!(!is(no), "{:?}", no); }
    }

    /// A real terminal with a shell in it: the shell, then what it starts, then
    /// the shell again
    #[test]
    fn the_program_that_has_the_terminal() {
        use std::process::{Command, Stdio};
        if Command::new("script").arg("--version").stdout(Stdio::null()).status().is_err() { eprintln!("SKIP: no script"); return; }
        let dir = std::env::temp_dir().join(format!("squeek-front-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let link = |n: &str| { let p = dir.join(n); let _ = std::os::unix::fs::symlink("/bin/sleep", &p); p };
        let (agent, other) = (link("claude"), link("editor"));
        let mut p = Command::new("script").args(["-qc", "exec bash --norc --noprofile -i", "/dev/null"])
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let mut keys = p.stdin.take().unwrap();
        let pid = p.id() as i32;
        let look = || one_of(children(pid)).and_then(in_front);
        let wait = |what: &str, ok: &dyn Fn(i32) -> bool| {
            for _ in 0..300 { if look().map(ok).unwrap_or(false) { return; } std::thread::sleep(Duration::from_millis(20)); }
            panic!("never seen: {}", what);
        };
        let named = |n: &'static str| move |p: i32| name_of(p).as_deref() == Some(n);
        wait("the shell", &named("bash"));
        assert!(!is_agent(look().unwrap()));
        writeln!(keys, "{} 1", agent.display()).unwrap();
        wait("the agent", &is_agent);
        let first = look().and_then(Stat::of).unwrap().start;
        wait("the shell again", &named("bash"));
        // a script that starts the agent, and an agent that has started an editor
        writeln!(keys, "(true; {} 1; true)", agent.display()).unwrap();
        wait("the agent behind a script", &is_agent);
        assert_ne!(look().and_then(Stat::of).unwrap().start, first);
        wait("the shell again", &named("bash"));
        writeln!(keys, "(exec -a claude bash -c '{} 1; true')", other.display()).unwrap();
        wait("the editor in front of the agent", &named("editor"));
        writeln!(keys, "exit").unwrap();
        drop(keys);
        let _ = p.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
