use crate::content::{self, Tests};
use crate::ipc;
use crate::paths;
use crate::protocol::{Found, Reply, Request, Row};
use crate::query::Query;
use crate::search::Sort;
use crate::win;
use rayon::prelude::*;
use std::fs::File;
use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS,
    PROCESS_INFORMATION, STARTUPINFOW,
};

const FIRST_CANDIDATES: usize = 250;
const CANDIDATES: usize = 4_000;
const LEAST_CANDIDATES: usize = 32;
const BETWEEN_LOOKS: Duration = Duration::from_millis(120);
const ENOUGH: Duration = Duration::from_secs(2);
const PATIENCE: Duration = Duration::from_secs(30);

fn spawn_detached() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let windowless = exe.with_file_name("trawl-gui.exe");
    let (program, argument) =
        if windowless.is_file() { (windowless, "--daemon") } else { (exe.with_file_name("trawl.exe"), "daemon") };
    let program_wide = win::wide(&program);
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    for flags in [base | CREATE_BREAKAWAY_FROM_JOB, base] {
        let mut line = win::wide(format!("\"{}\" {argument}", program.display()));
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            CreateProcessW(
                program_wide.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                std::ptr::null(),
                &startup,
                &mut process,
            )
        };
        if ok != 0 {
            unsafe {
                CloseHandle(process.hThread);
                CloseHandle(process.hProcess);
            }
            return Ok(());
        }
    }
    Err(io::Error::last_os_error())
}

fn run_task() -> bool {
    ipc::trial_pipe().is_none()
        && paths::is_installed_copy()
        && Command::new(win::system_program("schtasks.exe"))
            .args(["/Run", "/TN", paths::TASK])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

fn wait_for_pipe(limit: Duration) -> io::Result<File> {
    let deadline = Instant::now() + limit;
    loop {
        match ipc::connect() {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied || Instant::now() > deadline => {
                return Err(error);
            }
            Err(_) => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

pub struct Client {
    pipe: File,
}

impl Client {
    pub fn running() -> Option<Client> {
        ipc::connect().ok().map(|pipe| Client { pipe })
    }

    pub fn connect() -> Result<Client, String> {
        if let Some(client) = Client::running() {
            return Ok(client);
        }
        let started = run_task().then(|| wait_for_pipe(Duration::from_secs(4)));
        let pipe = match started {
            Some(Ok(pipe)) => pipe,
            _ => {
                spawn_detached().map_err(|e| format!("cannot start the indexer: {e}"))?;
                wait_for_pipe(Duration::from_secs(10))
                    .map_err(|e| format!("cannot reach the indexer: {e}"))?
            }
        };
        Ok(Client { pipe })
    }

    pub fn call(&mut self, request: &Request) -> Result<Reply, String> {
        let mut exchange = || {
            ipc::send(&mut self.pipe, &request.encode()?)?;
            Reply::decode(&ipc::receive(&mut self.pipe, ipc::MAX_REPLY)?)
        };
        match exchange() {
            Ok(Reply::Error { message }) => Err(message),
            Ok(reply) => Ok(reply),
            Err(error) => Err(format!("lost the connection to the indexer: {error}")),
        }
    }

    pub fn found(&mut self, request: &Request) -> Result<Found, String> {
        match self.call(request)? {
            Reply::Found(found) => Ok(found),
            _ => Err("unexpected reply from the indexer".into()),
        }
    }
}

#[derive(Clone)]
pub struct Hit {
    pub row: Row,
    pub lines: Vec<(usize, String)>,
}

pub struct Results {
    pub total: usize,
    pub offset: usize,
    pub hits: Vec<Hit>,
    pub ms: f64,
    pub note: Option<String>,
    pub instead: Option<String>,
}

#[derive(Clone, Copy)]
pub struct Options {
    pub sort: Sort,
    pub reverse: bool,
    pub offset: usize,
    pub limit: usize,
    pub near: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { sort: Sort::Relevance, reverse: false, offset: 0, limit: 20, near: true }
    }
}

pub fn looks_into_files(text: &str) -> Option<bool> {
    Query::parse(text).ok().map(|query| !query.content.is_empty())
}

pub fn search(client: &mut Client, text: &str, options: Options) -> Result<Results, String> {
    let started = Instant::now();
    look(client, text, options, |found, wanted, read, candidates| {
        let limit = if found.len() >= wanted { ENOUGH } else { PATIENCE };
        let note = || format!("looked into the first {read} of {candidates} candidates; add ext:, in: or a name to narrow");
        if started.elapsed() > limit { Err(note()) } else { Ok(()) }
    })
}

pub fn look(
    client: &mut Client,
    text: &str,
    options: Options,
    mut go_on: impl FnMut(&[Hit], usize, usize, usize) -> Result<(), String>,
) -> Result<Results, String> {
    let query = Query::parse(text).map_err(|e| e.to_string())?;
    let tests = Tests::new(&query.content)?;
    let limit = query.limit.map_or(options.limit, |limit| limit.saturating_sub(options.offset).min(options.limit));
    let request = |offset: usize, limit: usize| Request::Search {
        query: text.to_string(),
        sort: options.sort,
        reverse: options.reverse,
        offset,
        limit,
        near: options.near,
    };
    if tests.is_empty() {
        let found = client.found(&request(options.offset, limit))?;
        let hits = found.rows.into_iter().map(|row| Hit { row, lines: Vec::new() }).collect();
        let total = query.limit.map_or(found.total, |limit| found.total.min(limit));
        return Ok(Results { total, offset: options.offset, hits, ms: found.ms, note: found.note, instead: found.instead });
    }
    let started = Instant::now();
    content::next_round();
    let mut matched: Vec<Hit> = Vec::new();
    let mut read = 0;
    let (mut batch, mut piece) = (FIRST_CANDIDATES, FIRST_CANDIDATES);
    let (mut note, mut instead);
    'reading: loop {
        let found = client.found(&request(read, batch))?;
        batch = CANDIDATES;
        note = found.note;
        instead = found.instead;
        let mut rows = found.rows.into_iter().peekable();
        if rows.peek().is_none() {
            break;
        }
        while rows.peek().is_some() {
            let since = Instant::now();
            let some: Vec<Row> = rows.by_ref().take(piece).collect();
            read += some.len();
            let inspect = |row: Row| tests.check(&row).map(|lines| Hit { row, lines });
            matched.par_extend(some.into_par_iter().filter_map(inspect));
            if read >= found.total {
                break 'reading;
            }
            if let Err(reason) = go_on(&matched, options.offset + limit, read, found.total) {
                note = Some(reason);
                break 'reading;
            }
            let pace = BETWEEN_LOOKS.as_secs_f64() / since.elapsed().as_secs_f64().max(1e-6);
            piece = ((piece as f64 * pace.clamp(0.1, 4.0)) as usize).clamp(LEAST_CANDIDATES, CANDIDATES);
        }
    }
    let total = matched.len();
    let hits = matched.into_iter().skip(options.offset).take(limit).collect();
    Ok(Results { total, offset: options.offset, hits, ms: started.elapsed().as_secs_f64() * 1000.0, note, instead })
}
