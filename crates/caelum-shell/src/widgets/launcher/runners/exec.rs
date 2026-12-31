//! Carrying out search results' actions that are not application launches
//! or URL opens (those go through the launcher's own effects). Called on a
//! worker thread: each is a D-Bus round trip or a process start.

use super::Run;
use crate::apps::{self, DesktopEntry, Launch};

/// Desktop-entry `Exec` quoting for one argument.
fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains(|c: char| c.is_whitespace() || "\"'\\`$<>|&;*?#()~".contains(c))
    {
        return a.to_owned();
    }
    let mut s = String::with_capacity(a.len() + 2);
    s.push('"');
    for c in a.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// Starts `argv` as KIO's `CommandLauncherJob` would: a transient systemd
/// unit named after the program.
fn command(argv: &[String], terminal: bool) -> Result<(), String> {
    let program = argv.first().ok_or("empty command")?;
    let name = program.rsplit('/').next().unwrap_or(program).to_owned();
    let entry = DesktopEntry {
        id: name.clone(),
        name,
        exec: argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
        terminal,
        ..DesktopEntry::default()
    };
    apps::launch(&entry, &Launch::default()).map_err(|e| format!("{program}: {e}"))
}

/// `KIO::highlightInFileManager`: `org.freedesktop.FileManager1.ShowItems`.
fn reveal(url: &str) -> Result<(), String> {
    async_io::block_on(async {
        let c = crate::bus::connection(crate::bus::Bus::Session).await?;
        c.call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItems",
            &(vec![url.to_owned()], ""),
        )
        .await
        .map(|_| ())
    })
    .map_err(|e| format!("{url}: {e}"))
}

/// Carries out `run` (blocking).
pub fn execute(run: &Run) -> Result<(), String> {
    match run {
        Run::Reveal(url) => reveal(url),
        Run::Exec {
            env,
            argv,
            terminal,
        } => {
            let mut v = Vec::with_capacity(env.len() + argv.len() + 1);
            if !env.is_empty() {
                v.push("env".to_owned());
                v.extend(env.iter().cloned());
            }
            v.extend(argv.iter().cloned());
            command(&v, *terminal)
        }
        Run::Kcm { program, id } => command(&[(*program).to_owned(), id.clone()], false),
        Run::Konsole { profile } => command(
            &[
                "konsole".to_owned(),
                "--profile".to_owned(),
                profile.clone(),
            ],
            false,
        ),
        Run::Kill { pid, signal } => {
            // SAFETY: kill(2) with a pid and a signal number; no memory.
            let r = unsafe { libc::kill(*pid as libc::pid_t, *signal) };
            if r == 0 {
                Ok(())
            } else {
                Err(format!("kill {pid}: {}", std::io::Error::last_os_error()))
            }
        }
        Run::Remote {
            service,
            path,
            id,
            action,
        } => {
            super::dbus::run(service, path, id, action.as_deref());
            Ok(())
        }
        Run::Shortcut { component, action } => {
            crate::bus::call_noreply(
                crate::bus::Bus::Session,
                "org.kde.kglobalaccel".to_owned(),
                caelum_kglobalaccel::registry::dbus_path(component),
                "org.kde.kglobalaccel.Component",
                "invokeShortcut",
                (action.clone(),),
            );
            Ok(())
        }
        Run::CopyNotify {
            summary,
            body,
            icon,
            ..
        } => {
            crate::widgets::system_tray::volume::services::notify(
                (*summary).into(),
                body.clone(),
                icon,
            );
            Ok(())
        }
        // The launcher handles these itself.
        Run::App { .. } | Run::Open(_) | Run::Query(_) | Run::Copy(_) | Run::Session(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exec_quoting_round_trips() {
        let argv = ["/usr/bin/echo", "a b", "x\"y", "$HOME", "plain"];
        let line = argv
            .iter()
            .map(|a| super::quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(crate::apps::split_exec(&line).unwrap(), argv);
    }
}
