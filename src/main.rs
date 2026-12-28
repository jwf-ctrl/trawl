use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;
use trawl::client::{self, Client, Options};
use trawl::protocol::{Reply, Request, Sort};
use trawl::{bench, daemon, diagnose, document, format, mcp, setup};

const HELP: &str = "trawl: search every file on this PC

  trawl <query>          search (quote > < | ! in your shell)
      -n, --limit N      results to show (20)
      -s, --sort KEY     relevance name path size extension modified created
      -r, --reverse      flip the order
          --offset N     skip results
          --paths        full paths only
          --json         machine-readable output
  trawl spec             query syntax
  trawl du [folder]      what takes up space
  trawl status           what is indexed
  trawl drives           which drives are indexed; switch one with: trawl drives E: on|off
  trawl gui [query]      open the window
  trawl mcp              serve MCP on stdin/stdout
  trawl install          read NTFS directly, which is faster and finds every file (asks for admin)
  trawl uninstall
  trawl reindex | stop | daemon
  trawl bench            compare the speed with Everything, which has to be running (--cores N limits Trawl)
  trawl check C: [folder...]   test NTFS reading against the disk (admin; --report FILE)

A search that finds nothing tries close spellings, but not with --paths or --json.
exit code: 0 found, 1 nothing found, 2 error";

const BETWEEN_WORDS: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Args {
    words: Vec<String>,
    limit: Option<usize>,
    offset: usize,
    sort: Sort,
    reverse: bool,
    json: bool,
    paths: bool,
    help: bool,
    version: bool,
    owner: Option<String>,
    report: Option<String>,
    literal: bool,
    cores: usize,
}

fn parse(raw: Vec<String>) -> Result<Args, String> {
    let mut args = Args::default();
    let mut raw = raw.into_iter();
    while let Some(arg) = raw.next() {
        let mut value = |name: &str| raw.next().ok_or_else(|| format!("{name} needs a value"));
        let number = |text: String| text.parse::<usize>().map_err(|_| format!("'{text}' is not a number"));
        match arg.as_str() {
            "-n" | "--limit" => args.limit = Some(number(value("--limit")?)?),
            "--offset" => args.offset = number(value("--offset")?)?,
            "-s" | "--sort" => {
                let name = value("--sort")?;
                args.sort = Sort::parse(&name).ok_or_else(|| format!("unknown sort '{name}'"))?;
            }
            "-r" | "--reverse" => args.reverse = true,
            "--json" => args.json = true,
            "--paths" => args.paths = true,
            "-h" | "--help" => args.help = true,
            "-V" | "--version" => args.version = true,
            "--for" => args.owner = Some(value("--for")?),
            "--report" => args.report = Some(value("--report")?),
            "--cores" => args.cores = number(value("--cores")?)?,
            "--" => {
                args.literal |= args.words.is_empty();
                args.words.extend(raw.by_ref());
            }
            flag if flag.starts_with('-') && flag.len() > 1 => {
                return Err(format!("unknown option '{flag}' (put -- before a search term that starts with -)"));
            }
            _ => args.words.push(arg),
        }
    }
    Ok(args)
}

fn absolute(path: &str) -> String {
    std::path::absolute(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string())
}

fn term(word: &str, only: bool) -> String {
    if word.contains('"') {
        return word.to_string();
    }
    for function in ["in:", "parent:"] {
        if let Some(path) = word.strip_prefix(function) {
            let relative = path == "." || path == ".." || path.starts_with(".\\") || path.starts_with("./");
            let path = if relative { absolute(path) } else { path.to_string() };
            if !only || std::path::Path::new(&path).is_dir() {
                return format!("{function}\"{path}\"");
            }
        }
    }
    if !only && word.contains(char::is_whitespace) { format!("\"{word}\"") } else { word.to_string() }
}

fn here(part: &str) -> String {
    match part {
        "in:." => format!("in:\"{}\"", absolute(".")),
        "parent:." => format!("parent:\"{}\"", absolute(".")),
        _ => part.to_string(),
    }
}

fn query_of(words: &[String]) -> String {
    let joined = words.iter().map(|word| term(word, words.len() == 1)).collect::<Vec<_>>().join(" ");
    joined.split(' ').map(here).collect::<Vec<_>>().join(" ")
}

fn print(text: &str) {
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn waiting<T>(ask: impl FnOnce() -> T) -> T {
    let (sender, is_over) = mpsc::channel::<()>();
    let is_seen = std::io::stderr().is_terminal();
    let tell = move || {
        let mut client = None;
        let mut width = 0;
        while let Err(RecvTimeoutError::Timeout) = is_over.recv_timeout(BETWEEN_WORDS) {
            client = client.or_else(Client::running);
            let status = client.as_mut().map(|client: &mut Client| client.call(&Request::Status));
            let Some(Ok(Reply::Status(status))) = status else { continue };
            let read: Vec<_> = status.volumes.iter().filter(|volume| volume.state == "scanning").collect();
            if read.is_empty() {
                continue;
            }
            let roots = read.iter().map(|volume| volume.root.as_str()).collect::<Vec<_>>().join(", ");
            if !is_seen {
                eprintln!("reading {roots} for the first time, this can take a minute");
                return;
            }
            let files = format::count(read.iter().map(|volume| volume.entries).sum());
            let line = format!("reading {roots} for the first time: {files} files");
            eprint!("\r{line:<width$}");
            width = line.len();
        }
        if width > 0 {
            eprint!("\r{:width$}\r", "");
        }
    };
    let teller = std::thread::spawn(tell);
    let answer = ask();
    drop(sender);
    let _ = teller.join();
    answer
}

fn search(args: &Args) -> Result<bool, String> {
    let options = Options {
        sort: args.sort,
        reverse: args.reverse,
        offset: args.offset,
        limit: args.limit.unwrap_or(20),
        near: !args.json && !args.paths,
    };
    let mut client = Client::connect()?;
    let results = waiting(|| client::search(&mut client, &query_of(&args.words), options))?;
    if args.json {
        print(&format!("{}\n", format::results_json(&results)));
    } else if args.paths {
        results.hits.iter().for_each(|hit| print(&format!("{}\n", hit.row.path)));
        if let Some(note) = &results.note {
            eprintln!("note: {note}");
        }
    } else {
        print(&format::results(&results));
    }
    Ok(results.total > 0 && results.instead.is_none())
}

fn command(args: &Args) -> Result<bool, String> {
    let name = if args.literal { "" } else { args.words.first().map(String::as_str).unwrap_or_default() };
    let rest = args.words.get(1..).unwrap_or_default();
    match name {
        "spec" => print(trawl::SPEC),
        "mcp" => mcp::serve(std::io::stdin().lock(), std::io::stdout().lock()).map_err(|e| e.to_string())?,
        "daemon" => daemon::run().map_err(|e| format!("cannot start (is it already running?): {e}"))?,
        "gui" => trawl::launch_window(&query_of(rest))?,
        "status" => match Client::running() {
            None => print("not running; any search starts it\n"),
            Some(mut client) => match client.call(&Request::Status)? {
                Reply::Status(status) if args.json => {
                    print(&format!("{}\n", serde_json::to_string(&status).map_err(|e| e.to_string())?))
                }
                Reply::Status(status) => print(&format::status(&status)),
                _ => return Err("unexpected reply".into()),
            },
        },
        "stop" => {
            if let Some(mut client) = Client::running()
                && let Err(error) = client.call(&Request::Stop)
                && Client::running().is_some()
            {
                return Err(error);
            }
            print("stopped\n");
        }
        "drives" => {
            let mut client = Client::connect()?;
            if let [root, wish @ ("on" | "off")] = &rest.iter().map(String::as_str).collect::<Vec<_>>()[..] {
                client.call(&Request::Drive { root: root.to_string(), on: *wish == "on" })?;
            } else if !rest.is_empty() {
                return Err("usage: trawl drives [E: on|off]".into());
            }
            match client.call(&Request::Drives)? {
                Reply::Drives { drives } if args.json => {
                    print(&format!("{}\n", serde_json::to_string(&drives).map_err(|e| e.to_string())?))
                }
                Reply::Drives { drives } => print(&format::drives(&drives)),
                _ => return Err("unexpected reply".into()),
            }
        }
        "reindex" => {
            Client::connect()?.call(&Request::Reindex)?;
            print("reindexing; see trawl status\n");
        }
        "du" => {
            let path = (!rest.is_empty()).then(|| absolute(&rest.join(" ")));
            let request = Request::Du { path, limit: args.limit.unwrap_or(10) };
            let mut client = Client::connect()?;
            match waiting(|| client.call(&request))? {
                Reply::Usage { usage, .. } if args.json => {
                    print(&format!("{}\n", serde_json::to_string(&usage).map_err(|e| e.to_string())?))
                }
                Reply::Usage { usage, note, .. } => print(&format::usage(&usage, note.as_deref())),
                _ => return Err("unexpected reply".into()),
            }
        }
        "install" => print(&format!("{}\n", setup::install(args.owner.as_deref())?)),
        "uninstall" => print(&format!("{}\n", setup::uninstall()?)),
        "bench" => bench::run(args.cores)?,
        "check" => {
            let Some(drive) = rest.first() else { return Err("usage: trawl check C: [folder...]".into()) };
            let drive = drive.trim_end_matches('\\').to_uppercase();
            let mut out: Box<dyn Write> = match &args.report {
                Some(file) => Box::new(std::fs::File::create(file).map_err(|e| format!("cannot write {file}: {e}"))?),
                None => Box::new(std::io::stdout()),
            };
            diagnose::check(&drive, &rest[1..], &mut out).map_err(|e| {
                let message = format!("check failed (needs an administrator prompt): {e}");
                let _ = writeln!(out, "{message}");
                message
            })?;
        }
        _ => return search(args),
    }
    Ok(true)
}

fn main() -> ExitCode {
    if std::env::args().nth(1).is_some_and(|first| first == document::READER) {
        document::serve();
        return ExitCode::SUCCESS;
    }
    let outcome = parse(std::env::args().skip(1).collect()).and_then(|args| {
        if args.version {
            print(concat!("trawl ", env!("CARGO_PKG_VERSION"), "\n"));
            return Ok(true);
        }
        if args.help || (args.words.is_empty() && !args.literal) {
            print(&format!("{HELP}\n"));
            return Ok(true);
        }
        command(&args)
    });
    match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("trawl: {message}");
            ExitCode::from(2)
        }
    }
}
