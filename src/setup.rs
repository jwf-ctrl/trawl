use crate::client::Client;
use crate::paths::{self, TASK};
use crate::protocol::{Reply, Request};
use crate::reach::{self, Reach};
use crate::store::Store;
use crate::win;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOCLOSEPROCESS, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

const BINARIES: [&str; 2] = ["trawl.exe", "trawl-gui.exe"];

fn failed(what: &str) -> impl Fn(io::Error) -> String {
    move |error| format!("{what}: {error}")
}

fn elevate(arguments: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(failed("cannot find this program"))?;
    let verb = win::wide("runas");
    let file = win::wide(&exe);
    let parameters = win::wide(arguments);
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_HIDE;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err("administrator approval was not given; nothing changed".into());
    }
    let mut code = 1;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    if code == 0 { Ok(()) } else { Err("the elevated step failed; run it from an administrator prompt to see why".into()) }
}

fn schtasks(arguments: &[&str]) -> Result<(), String> {
    let output = Command::new(win::system_program("schtasks.exe"))
        .args(arguments)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .map_err(failed("cannot run schtasks"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("schtasks failed: {}", String::from_utf8_lossy(&output.stderr).trim()))
    }
}

fn stop_service() {
    let Some(mut client) = Client::running() else { return };
    let process = match client.call(&Request::Status) {
        Ok(Reply::Status(status)) => unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, status.pid) },
        _ => std::ptr::null_mut(),
    };
    let _ = client.call(&Request::Stop);
    if !process.is_null() {
        unsafe {
            WaitForSingleObject(process, 60_000);
            CloseHandle(process);
        }
    }
}

fn delete_at_reboot(path: &Path) {
    unsafe { MoveFileExW(win::wide(path).as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
}

fn set_aside(path: &Path) -> io::Result<()> {
    if !path.exists() || std::fs::remove_file(path).is_ok() {
        return Ok(());
    }
    let aside = path.with_extension(format!("old-{}-{}", win::now(), std::process::id()));
    std::fs::rename(path, &aside)?;
    delete_at_reboot(&aside);
    Ok(())
}

fn task_xml(sid: &str, program: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Keeps the Trawl file index current</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>6</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{}</Command><Arguments>--daemon</Arguments></Exec></Actions>
</Task>
"#,
        program.display()
    )
}

pub fn install(for_user: Option<&str>) -> Result<String, String> {
    let sid = win::user_sid().map_err(failed("cannot read your user id"))?;
    let folder = paths::install_dir().ok_or("cannot find Program Files")?;
    let source = std::env::current_exe().map_err(failed("cannot find this program"))?;
    let source = source.parent().ok_or("cannot find this program's folder")?;
    if let Some(missing) = BINARIES.iter().find(|name| !source.join(name).is_file()) {
        return Err(format!("{missing} must sit next to this program"));
    }
    if !win::is_elevated() {
        elevate(&format!("install --for {sid}"))?;
        offer(&folder);
        return Ok(format!(
            "installed to {}; the indexer now starts at logon with the rights to read NTFS directly. \
             Trawl is in the start menu and in the menu of every folder. `trawl` works in new consoles",
            folder.display()
        ));
    }
    if for_user.is_some_and(|expected| expected != sid) {
        return Err("approve the prompt with your own administrator account".into());
    }
    stop_service();
    std::fs::create_dir_all(&folder).map_err(failed("cannot create the install folder"))?;
    if source != folder {
        for name in BINARIES {
            let target = folder.join(name);
            set_aside(&target)
                .and_then(|()| std::fs::copy(source.join(name), &target))
                .map_err(failed(&format!("cannot copy {name}")))?;
        }
    }
    let definition = folder.join("task.xml");
    let xml = task_xml(&sid, &folder.join("trawl-gui.exe"));
    let bytes: Vec<u8> = [0xFEFF].into_iter().chain(xml.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    std::fs::write(&definition, bytes).map_err(failed("cannot write the task definition"))?;
    let created = schtasks(&["/Create", "/F", "/TN", TASK, "/XML", &definition.to_string_lossy()]);
    let _ = std::fs::remove_file(&definition);
    created?;
    stop_service();
    schtasks(&["/Run", "/TN", TASK])?;
    if for_user.is_none() {
        offer(&folder);
    }
    Ok(format!("installed to {}", folder.display()))
}

fn offer(folder: &Path) {
    if let Some(reach) = Reach::usual() {
        reach.offer(folder);
    }
    // Explorer caches the icons of programs.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

fn withdraw(folder: &Path) {
    if let Some(reach) = Reach::usual() {
        reach.withdraw(folder);
    }
    reach::forget_start();
    if !win::is_elevated() {
        Store::new(paths::data_dir()).sweep(None);
    }
}

pub fn uninstall() -> Result<String, String> {
    let folder = paths::install_dir().ok_or("cannot find Program Files")?;
    if !win::is_elevated() {
        elevate("uninstall")?;
        withdraw(&folder);
        return Ok("uninstalled".into());
    }
    withdraw(&folder);
    stop_service();
    let _ = schtasks(&["/Delete", "/F", "/TN", TASK]);
    let _ = std::fs::remove_dir_all(folder.join("data"));
    for name in BINARIES {
        set_aside(&folder.join(name)).map_err(failed(&format!("cannot remove {name}")))?;
    }
    if std::fs::remove_dir(&folder).is_err() {
        delete_at_reboot(&folder);
    }
    Ok("uninstalled".into())
}
