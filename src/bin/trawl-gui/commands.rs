use crate::canvas::EMPTY;
use crate::export::{self, Source};
use crate::list::{self, COLUMNS, Column};
use crate::look;
use crate::preview::{self, Body, Look, Manner};
use crate::settings::{self, Named, Theme};
use crate::shell::{self, Chosen, Line};
use crate::stage::{self, Shown};
use crate::{App, Handles, Update, frame, handles, post, redraw, send, text_of, with};
use std::time::Duration;
use trawl::client::{self, Client, Hit};
use trawl::format;
use trawl::protocol::{DriveChoice, Reply, Request, Sort};
use trawl::{setup, win};
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::UpdateWindow;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

macro_rules! commands {
    ($($name:ident),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Command {
            $($name),+
        }

        const ALL: &[Command] = &[$(Command::$name),+];
    };
}

commands! {
    Open, OpenElevated, Reveal, Terminal, SearchInside, Copy, Cut, CopyPath, CopyName, Rename, Delete, Erase,
    Properties, Export, Bookmark, Preview, Thumbnails, Help, OnTop, Resident, Hotkey, Remember, Forget, Light, Dark,
    AsSystem, Relevance, Install, Menu, Close, Quit,
}

const BOOKMARKS: u32 = 1_000;
const HISTORY: u32 = 2_000;
const COLUMN: u32 = 3_000;
const UNBOOKMARK: u32 = 3_500;
const DRIVE: u32 = 4_000;
const MOST_LINES: usize = 25;
const MOST_FILES: usize = 100_000;
const ROWS_PATIENCE: Duration = Duration::from_secs(5);

impl Command {
    fn id(self) -> u32 {
        self as u32 + 1
    }

    fn of(id: u32) -> Option<Command> {
        ALL.get(id.checked_sub(1)? as usize).copied()
    }

    fn line(self, text: &str) -> Line {
        Line::new(self.id(), text)
    }

    fn switch(self, text: &str, is_on: bool) -> Line {
        Line::checked(self.id(), text, is_on)
    }
}

fn say(text: impl Into<String>) {
    if let Some(windows) = handles() {
        with(|app| app.notice = Some(text.into()));
        frame::redraw_status(windows.main);
    }
}

fn chosen(windows: Handles) -> Vec<Hit> {
    let mut items = list::selected(windows.list, MOST_FILES);
    if items.is_empty() {
        if with(|app| app.listing.total() > 0 && app.listing.answers(app.ask.seq)) != Some(true) {
            return Vec::new();
        }
        items.push(0);
    }
    let known = with(|app| app.listing.on_hand(&items).ok_or_else(|| app.listing.ask(items, &app.jobs)));
    let answer = match known {
        Some(Ok(hits)) => return hits,
        Some(Err(answer)) => answer.recv_timeout(ROWS_PATIENCE),
        None => return Vec::new(),
    };
    let problem = match answer {
        Ok(Some(hits)) => return hits,
        Ok(None) => "The list has changed. Please select the files again.",
        Err(_) => "The indexer does not answer. Please try again.",
    };
    list::set_state(windows.list, -1, 0, LVIS_SELECTED);
    say(problem);
    Vec::new()
}

fn empty_preview(app: &mut App) {
    if matches!(app.preview.body, Body::Opening(_) | Body::Live) {
        app.stage.clear();
    }
    app.preview.serial += 1;
    app.preview.body = Body::Nothing;
    app.preview.about.clear();
    app.preview.reason = None;
    app.preview.hit = None;
}

pub fn leave_document() {
    let is_done = with(|app| {
        let is_staged = matches!(app.preview.body, Body::Opening(_) | Body::Live);
        is_staged.then(|| {
            let is_done = app.stage.clear();
            app.preview.body = Body::Nothing;
            empty_preview(app);
            is_done
        })
    });
    if let Some(is_done) = is_done.flatten() {
        stage::await_farewell(is_done);
        if let Some(windows) = handles() {
            redraw(windows.pane);
        }
    }
}

pub fn stage_document(windows: Handles) {
    if with(|app| matches!(app.preview.body, Body::Opening(_))) != Some(true) {
        return;
    }
    unsafe { UpdateWindow(windows.pane) };
    let Some(room) = with(|app| app.preview.room) else { return };
    let host = frame::stage_window(windows.pane, room);
    let old = with(|app| match (&app.preview.body, &app.preview.hit) {
        (Body::Opening(class), Some(hit)) => app.stage.show(app.preview.serial, hit.row.path.clone(), *class, host),
        _ => vec![host],
    });
    let gone = stage::retire(old.unwrap_or_default());
    with(|app| app.stage.forget(&gone));
}

pub fn staged(windows: Handles, shown: Shown) {
    let is_there = with(|app| {
        let is_awaited = shown.serial == app.preview.serial && matches!(app.preview.body, Body::Opening(_));
        if is_awaited && shown.is_there {
            app.preview.body = Body::Live;
        }
        is_awaited.then_some(shown.is_there)
    });
    match is_there.flatten() {
        Some(true) => redraw(windows.pane),
        Some(false) => look_again(Manner::Plain),
        None => {}
    }
}

pub fn look_again(manner: Manner) {
    let Some(windows) = handles() else { return };
    if let Some(Some(hit)) = with(|app| app.preview.hit.clone()) {
        look_at(windows, Some(hit), manner);
    }
}

fn look_at(windows: Handles, hit: Option<Hit>, manner: Manner) {
    let mut pane = EMPTY;
    unsafe { GetClientRect(windows.pane, &mut pane) };
    with(|app| {
        empty_preview(app);
        app.preview.help = false;
        app.preview.hit = hit.clone();
        if let Some(hit) = hit {
            let size = preview::picture_size(app, pane);
            let _ = app.looks.send(Look { serial: app.preview.serial, hit, size, manner });
        }
    });
    redraw(windows.pane);
}

pub fn look_at_selection() {
    let Some(windows) = handles() else { return };
    let focused = send(windows.list, LVM_GETNEXTITEM, usize::MAX, (LVNI_FOCUSED | LVNI_SELECTED) as isize);
    let item = if focused >= 0 { Some(focused as usize) } else { list::selected(windows.list, 1).first().copied() };
    let other = with(|app| {
        if !app.settings.preview {
            return None;
        }
        let hit = item.and_then(|item| app.hit(item));
        let path = |hit: &Option<Hit>| hit.as_ref().map(|hit| hit.row.path.clone());
        (path(&hit) != path(&app.preview.hit)).then_some(hit)
    });
    if let Some(Some(hit)) = other {
        look_at(windows, hit, Manner::Usual);
    }
    frame::redraw_status(windows.main);
}

pub fn selection_changed() {
    look_at_selection();
    crate::catch_up();
}

fn toggle_preview(windows: Handles, help: bool) {
    with(|app| {
        let is_same = app.preview.help == help;
        app.settings.preview = !(app.settings.preview && is_same);
        app.preview.help = help;
        app.preview.scroll = 0;
        empty_preview(app);
        app.settings.save();
    });
    frame::arrange(windows.main);
    if !help {
        look_at_selection();
    }
    redraw(windows.pane);
}

fn rename_selected(windows: Handles) {
    let focused = send(windows.list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
    if focused >= 0 && with(|app| app.hit(focused as usize).is_some()) == Some(true) {
        unsafe { SetFocus(windows.list) };
        send(windows.list, LVM_EDITLABELW, focused as usize, 0);
    }
}

pub fn begin_rename(list: HWND, item: usize) {
    let editor = send(list, LVM_GETEDITCONTROL, 0, 0) as HWND;
    let hit = with(|app| {
        let hit = app.hit(item);
        app.renaming = hit.as_ref().map(|hit| hit.row.path.clone());
        hit
    });
    let Some(hit) = hit.flatten() else { return };
    let name = list::split(&hit.row.path).1;
    let stem = if hit.row.dir { name } else { name.rsplit_once('.').map_or(name, |(stem, _)| if stem.is_empty() { name } else { stem }) };
    send(editor, EM_SETSEL, 0, stem.encode_utf16().count() as isize);
}

pub fn end_rename(item: usize, name: &str) {
    let Some(windows) = handles() else { return };
    let Some(path) = with(|app| app.renaming.take()).flatten() else { return };
    let (folder, old) = list::split(&path);
    let name = name.trim();
    if name.is_empty() || name == old {
        return;
    }
    if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        say(r#"A name cannot contain \ / : * ? " < > |"#);
        return;
    }
    let target = format!("{folder}{name}");
    leave_document();
    let is_taken = !name.eq_ignore_ascii_case(old) && std::fs::symlink_metadata(&target).is_ok();
    if is_taken {
        say(format!("There is already a file named {name}"));
    } else if std::fs::rename(&path, &target).is_ok() || shell::rename(windows.main, &path, name) {
        with(|app| app.listing.rename(item, &path, target));
        redraw(windows.list);
    } else {
        say(format!("{old} could not be renamed"));
    }
}

fn is_sure(windows: Handles, question: &str) -> bool {
    let (text, title) = (win::wide(question), win::wide("Trawl"));
    let flags = MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2;
    unsafe { MessageBoxW(windows.main, text.as_ptr(), title.as_ptr(), flags) == IDYES }
}

fn delete(windows: Handles, for_good: bool) {
    if list::selected(windows.list, 1).is_empty() {
        return;
    }
    let paths: Vec<String> = chosen(windows).into_iter().map(|hit| hit.row.path).collect();
    let what = match paths.as_slice() {
        [] => return,
        [one] => list::split(one).1.to_string(),
        many => format!("{} files and folders", many.len()),
    };
    if !for_good && paths.len() > 1 && !is_sure(windows, &format!("Move {what} to the recycle bin?")) {
        return;
    }
    leave_document();
    if shell::delete(windows.main, &paths, for_good) {
        list::set_state(windows.list, -1, 0, LVIS_SELECTED);
    } else {
        say(format!("{what} could not be deleted"));
    }
}

fn save_list(windows: Handles) {
    if with(|app| app.is_partial) == Some(true) {
        say("Still looking into files. The list can be exported once that is done.");
        return;
    }
    let Some(path) = export::ask_where(windows.main) else { return };
    let source = with(|app| {
        if client::looks_into_files(&app.ask.text()) == Some(false) {
            return Source::Search(app.ask.clone());
        }
        let mut hits: Vec<_> = app.listing.hits().collect();
        hits.sort_by_key(|hit| hit.0);
        Source::Rows(hits.into_iter().map(|hit| hit.1.row.clone()).collect())
    });
    let Some(source) = source else { return };
    say("Writing…");
    let target = windows.main as usize;
    std::thread::spawn(move || post(target, Update::Notice(export::run(source, &path))));
}

fn bookmark(windows: Handles) {
    let query = text_of(windows.edit).trim().to_string();
    if query.is_empty() {
        return;
    }
    let is_new = with(|app| {
        let bookmarks = &mut app.settings.bookmarks;
        let is_new = bookmarks.iter().all(|other| other.query != query);
        if is_new {
            bookmarks.push(Named { name: query.clone(), query: query.clone() });
            app.settings.save();
        }
        is_new
    });
    say(if is_new == Some(true) { "Bookmarked. Find it in the menu." } else { "Already among the bookmarks." });
}

pub fn apply_colors(windows: Handles) {
    let Some(colors) = with(|app| {
        app.colors = crate::palette(app.settings.theme);
        app.colors
    }) else {
        return;
    };
    look::color_menus(colors.dark);
    frame::color(windows, colors);
}

fn choose_theme(windows: Handles, theme: Theme) {
    with(|app| {
        app.settings.theme = theme;
        app.settings.save();
    });
    apply_colors(windows);
}

fn become_resident(windows: Handles) {
    let settings = with(|app| {
        app.settings.resident = !app.settings.resident;
        app.settings.save();
        app.settings.clone()
    });
    if let Some(settings) = settings {
        settings.start_with_windows();
        frame::show_in_tray(windows.main, settings.resident);
        if settings.resident && !frame::register_hotkey(windows.main, &settings.hotkey) {
            say(format!("{} is taken by another program. Choose another shortcut in the menu.", settings.hotkey));
        } else if settings.resident {
            say(format!("{} brings this window up from anywhere", settings.hotkey));
        }
    }
}

pub fn take_hotkey(key: u16) -> bool {
    if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN].contains(&key) {
        return true;
    }
    with(|app| app.awaits_hotkey = false);
    let Some(windows) = handles() else { return true };
    let held = |key: u16| unsafe { GetAsyncKeyState(key as i32) } < 0;
    let mut modifiers = 0;
    for (keys, modifier) in [
        ([VK_CONTROL, VK_CONTROL], MOD_CONTROL),
        ([VK_MENU, VK_MENU], MOD_ALT),
        ([VK_SHIFT, VK_SHIFT], MOD_SHIFT),
        ([VK_LWIN, VK_RWIN], MOD_WIN),
    ] {
        if keys.into_iter().any(held) {
            modifiers |= modifier;
        }
    }
    let Some(name) = settings::name_hotkey(modifiers, key) else {
        say("The shortcut stays as it was");
        return true;
    };
    if frame::register_hotkey(windows.main, &name) {
        with(|app| {
            app.settings.hotkey = name.clone();
            app.settings.save();
        });
        say(format!("{name} brings this window up from anywhere"));
    } else {
        say(format!("{name} is taken by another program"));
        if let Some(old) = with(|app| app.settings.hotkey.clone()) {
            frame::register_hotkey(windows.main, &old);
        }
    }
    true
}

fn note_use(windows: Handles, paths: &[String]) {
    let query = text_of(windows.edit);
    with(|app| {
        app.settings.searched(&query);
        paths.iter().take(10).for_each(|path| app.settings.opened(path));
        app.settings.save();
    });
}

fn install(windows: Handles) {
    let target = windows.main as usize;
    say("Waiting for your approval…");
    std::thread::spawn(move || {
        let outcome = setup::install(None).unwrap_or_else(|message| message);
        post(target, Update::Notice(outcome));
    });
}

fn drives() -> Result<Vec<DriveChoice>, String> {
    match Client::running().map(|mut client| client.call(&Request::Drives)) {
        Some(Ok(Reply::Drives { drives })) => Ok(drives),
        Some(Err(error)) => Err(error),
        Some(Ok(_)) | None => Err("The indexer does not answer".into()),
    }
}

fn drive_lines(drives: &Result<Vec<DriveChoice>, String>) -> Vec<Line> {
    let drives = match drives {
        Ok(drives) => drives,
        Err(error) => return vec![Line::note(shell::escaped(error))],
    };
    let line = |(at, drive): (usize, &DriveChoice)| {
        let name = format!("{}  {}", drive.root, shell::escaped(&drive.label));
        Line::checked(DRIVE + at as u32, format!("{}\t{}", name.trim_end(), format::place(drive.place)), drive.on)
    };
    let mut lines: Vec<Line> = drives.iter().enumerate().map(line).collect();
    lines.extend([Line::Gap, Line::note("Ticked drives are searched")]);
    lines
}

fn switch_drive(windows: Handles, drive: &DriveChoice) {
    let (target, root, on) = (windows.main as usize, drive.root.clone(), !drive.on);
    std::thread::spawn(move || {
        let request = Request::Drive { root: root.clone(), on };
        let outcome = Client::connect().and_then(|mut client| client.call(&request));
        post(target, Update::Notice(match outcome {
            Ok(_) if on => format!("{root} is being read. Its files turn up here as they are found."),
            Ok(_) => format!("{root} is no longer searched"),
            Err(error) => format!("{root} stays as it is: {error}"),
        }));
    });
}

pub fn perform(command: Command) {
    let Some(windows) = handles() else { return };
    let paths = || -> Vec<String> { chosen(windows).into_iter().map(|hit| hit.row.path).collect() };
    match command {
        Command::Open | Command::OpenElevated => {
            let paths = paths();
            note_use(windows, &paths);
            paths.iter().take(20).for_each(|path| shell::open(windows.main, path, command == Command::OpenElevated));
        }
        Command::Reveal => {
            let paths = paths();
            note_use(windows, &paths);
            shell::reveal(&paths);
        }
        Command::Terminal => {
            if let Some(hit) = chosen(windows).first() {
                shell::terminal(windows.main, &hit.row.path, hit.row.dir);
            }
        }
        Command::SearchInside => {
            if let Some(hit) = chosen(windows).first() {
                search_inside(if hit.row.dir { &hit.row.path } else { list::split(&hit.row.path).0 });
            }
        }
        Command::Copy | Command::Cut => {
            let paths = paths();
            if !paths.is_empty() && shell::copy_files(windows.main, &paths, command == Command::Cut) {
                let verb = if command == Command::Cut { "cut" } else { "copied, as files and as paths" };
                say(if paths.len() == 1 { format!("{} {verb}", paths[0]) } else { format!("{} files {verb}", paths.len()) });
            }
        }
        Command::CopyPath => {
            shell::copy_text(windows.main, &paths().join("\r\n"));
        }
        Command::CopyName => {
            let paths = paths();
            let names: Vec<&str> = paths.iter().map(|path| list::split(path).1).collect();
            shell::copy_text(windows.main, &names.join("\r\n"));
        }
        Command::Rename => rename_selected(windows),
        Command::Delete => delete(windows, false),
        Command::Erase => delete(windows, true),
        Command::Properties => shell::properties(&paths()),
        Command::Export => save_list(windows),
        Command::Bookmark => bookmark(windows),
        Command::Preview => toggle_preview(windows, false),
        Command::Help => toggle_preview(windows, true),
        Command::Thumbnails => {
            crate::remember_columns();
            with(|app| {
                app.settings.thumbnails = !app.settings.thumbnails;
                app.settings.save();
            });
            list::set_up(windows.list);
            frame::arrange(windows.main);
            redraw(windows.list);
        }
        Command::OnTop => {
            let on_top = with(|app| {
                app.settings.on_top = !app.settings.on_top;
                app.settings.save();
                app.settings.on_top
            });
            frame::keep_on_top(windows.main, on_top == Some(true));
            say(if on_top == Some(true) { "This window stays on top" } else { "This window no longer stays on top" });
        }
        Command::Resident => become_resident(windows),
        Command::Hotkey => {
            with(|app| app.awaits_hotkey = true);
            unsafe { SetFocus(windows.list) };
            say("Press the new shortcut, such as Ctrl+Alt+Space. Any other key cancels.");
        }
        Command::Remember => {
            with(|app| {
                app.settings.remember = !app.settings.remember;
                app.settings.save();
            });
        }
        Command::Forget => {
            with(|app| {
                app.settings.history.clear();
                app.settings.opened.clear();
                app.settings.save();
            });
            say("The history is empty now");
            crate::search();
        }
        Command::Light => choose_theme(windows, Theme::Light),
        Command::Dark => choose_theme(windows, Theme::Dark),
        Command::AsSystem => choose_theme(windows, Theme::System),
        Command::Relevance => crate::choose_order(Sort::Relevance, false),
        Command::Install => install(windows),
        Command::Menu => main_menu(windows, None),
        Command::Close => {
            send(windows.main, WM_CLOSE, 0, 0);
        }
        Command::Quit => {
            unsafe { DestroyWindow(windows.main) };
        }
    }
}

pub fn search_inside(folder: &str) {
    crate::choose_filter(None);
    let folder = if folder.len() > 3 { folder.trim_end_matches('\\') } else { folder };
    crate::show_query(&format!("in:\"{folder}\" "));
}

fn numbered(base: u32, names: impl Iterator<Item = String>) -> Vec<Line> {
    let short = |name: String| shell::escaped(&name.chars().take(70).collect::<String>());
    names.take(MOST_LINES).enumerate().map(|(at, name)| Line::new(base + at as u32, short(name))).collect()
}

fn toggle_column(windows: Handles, column: Column) {
    crate::remember_columns();
    with(|app| {
        let name = format!("{column:?}");
        if let Some(shown) = app.settings.columns.iter_mut().find(|shown| shown.column == name) {
            shown.shown = !shown.shown;
        }
        app.columns = crate::columns_of(&app.settings);
        app.settings.save();
    });
    list::set_up(windows.list);
    frame::arrange(windows.main);
}

fn column_lines() -> Vec<Line> {
    let shown = with(|app| app.columns.clone()).unwrap_or_default();
    let choices = COLUMNS.iter().enumerate().filter(|(_, spec)| spec.column != Column::Name);
    choices.map(|(at, spec)| Line::checked(COLUMN + at as u32, spec.title, shown.contains(&spec.column))).collect()
}

fn choose(windows: Handles, id: u32) {
    let nth = |list: &[Named], at: u32| list.get(at as usize).map(|named| named.query.clone());
    match id {
        0 => {}
        BOOKMARKS..HISTORY => {
            if let Some(query) = with(|app| nth(&app.settings.bookmarks, id - BOOKMARKS)).flatten() {
                crate::show_query(&query);
            }
        }
        HISTORY..COLUMN => {
            if let Some(query) = with(|app| app.settings.history.get((id - HISTORY) as usize).cloned()).flatten() {
                crate::show_query(&query);
            }
        }
        COLUMN..UNBOOKMARK => {
            if let Some(spec) = COLUMNS.get((id - COLUMN) as usize) {
                toggle_column(windows, spec.column);
            }
        }
        UNBOOKMARK.. => {
            with(|app| {
                let at = (id - UNBOOKMARK) as usize;
                if at < app.settings.bookmarks.len() {
                    app.settings.bookmarks.remove(at);
                    app.settings.save();
                }
            });
        }
        _ => {
            if let Some(command) = Command::of(id) {
                perform(command);
            }
        }
    }
}

fn mouse() -> POINT {
    let mut at = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut at) };
    at
}

pub fn column_menu(windows: Handles) {
    choose(windows, shell::menu(windows.main, mouse(), &column_lines()));
}

pub fn main_menu(windows: Handles, at: Option<POINT>) {
    let at = at.or_else(|| frame::menu_corner(windows.main)).unwrap_or_else(mouse);
    let Some(settings) = with(|app| app.settings.clone()) else { return };
    let mut bookmarks = numbered(BOOKMARKS, settings.bookmarks.iter().map(|bookmark| bookmark.name.clone()));
    if bookmarks.is_empty() {
        bookmarks.push(Line::note("None yet"));
    } else {
        let lines = numbered(UNBOOKMARK, settings.bookmarks.iter().map(|bookmark| bookmark.name.clone()));
        bookmarks.extend([Line::Gap, Line::More { text: "Remove".into(), lines }]);
    }
    let mut history = numbered(HISTORY, settings.history.iter().cloned());
    if history.is_empty() {
        history.push(Line::note("Nothing yet"));
    }
    history.extend([
        Line::Gap,
        Command::Remember.switch("Remember searches and opened files", settings.remember),
        Command::Forget.line("Forget all of it"),
    ]);
    let themes = vec![
        Command::AsSystem.switch("As Windows", settings.theme == Theme::System),
        Command::Light.switch("Light", settings.theme == Theme::Light),
        Command::Dark.switch("Dark", settings.theme == Theme::Dark),
    ];
    let drives = drives();
    let hotkey = format!("Shortcut: {}…", settings.hotkey);
    let mut lines = vec![
        Command::Bookmark.line("Bookmark this search\tCtrl+D"),
        Line::More { text: "Bookmarks".into(), lines: bookmarks },
        Line::More { text: "History".into(), lines: history },
        Command::Export.line("Export this list…\tCtrl+S"),
        Line::Gap,
        Command::Preview.switch("Preview\tCtrl+P", settings.preview),
        Command::Thumbnails.switch("Thumbnails\tCtrl+G", settings.thumbnails),
        Line::More { text: "Columns".into(), lines: column_lines() },
        Command::Relevance.line("Sort by best match"),
        Line::More { text: "Colors".into(), lines: themes },
        Command::OnTop.switch("Stay on top\tCtrl+T", settings.on_top),
        Line::Gap,
        Line::More { text: "Drives".into(), lines: drive_lines(&drives) },
        Command::Resident.switch("Start with Windows, stay in the background", settings.resident),
        Command::Hotkey.line(&hotkey),
        Command::Help.line("Search syntax\tF1"),
    ];
    if !trawl::paths::is_installed_copy() {
        lines.push(Command::Install.line("Install, and read drives directly…"));
    }
    lines.extend([Line::Gap, Command::Quit.line("Quit")]);
    let id = shell::menu(windows.main, at, &lines);
    match id.checked_sub(DRIVE).and_then(|at| drives.as_ref().ok()?.get(at as usize)) {
        Some(drive) => switch_drive(windows, drive),
        None => choose(windows, id),
    }
}

pub fn tray_menu(windows: Handles) {
    let lines = [Line::new(1, "Show Trawl"), Line::Gap, Line::new(2, "Quit")];
    // Without this the menu would stay when the user clicks elsewhere.
    unsafe { SetForegroundWindow(windows.main) };
    match shell::menu(windows.main, mouse(), &lines) {
        1 => frame::show(windows.main),
        2 => perform(Command::Quit),
        _ => {}
    }
}

pub fn file_menu(windows: Handles) {
    if list::selected(windows.list, 1).is_empty() {
        return;
    }
    let hits = chosen(windows);
    let Some(first) = hits.first() else { return };
    let mut lines = vec![
        Command::Reveal.line("Show in folder\tCtrl+Enter"),
        Command::CopyPath.line("Copy path\tCtrl+Shift+C"),
        Command::CopyName.line("Copy name"),
        Command::Terminal.line("Open terminal here"),
        Command::SearchInside.line(if first.row.dir { "Search in this folder" } else { "Search in the same folder" }),
        Line::Gap,
    ];
    let paths: Vec<String> = hits.iter().take(1_000).map(|hit| hit.row.path.clone()).collect();
    if hits.len() > paths.len() {
        lines.insert(0, Line::note(format!("The first {} files", paths.len())));
    }
    match shell::file_menu(windows.main, mouse(), &lines, &paths) {
        Chosen::Own(id) => choose(windows, id),
        Chosen::Rename => rename_selected(windows),
        Chosen::Shell => note_use(windows, &[]),
        Chosen::Nothing => {}
    }
}

pub fn drag(windows: Handles) {
    let paths: Vec<String> = chosen(windows).into_iter().map(|hit| hit.row.path).collect();
    if !paths.is_empty() {
        shell::drag(windows.main, &paths);
    }
}
