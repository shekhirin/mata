//! `mata-server user ...`: the only way sync accounts are created or changed.
//!
//! Passwords are read from stdin, never from argv, because command lines are
//! visible to every local user through `ps`.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use mata_sync::auth::PBKDF2_SHA256_ITERATIONS;

use crate::accounts;

pub enum AdminError {
    Usage(String),
    Failed(String),
}

enum Action {
    Add,
    Passwd,
    Remove,
    List,
}

pub fn run(mut argv: impl Iterator<Item = String>) -> Result<(), AdminError> {
    let action = match argv.next().as_deref() {
        Some("add") => Action::Add,
        Some("passwd") => Action::Passwd,
        Some("remove") => Action::Remove,
        Some("list") => Action::List,
        Some(other) => return Err(AdminError::Usage(format!("unknown user command: {other}"))),
        None => return Err(AdminError::Usage("missing user command".to_string())),
    };

    let mut name = None;
    let mut data_dir = None;
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--data-dir" => {
                let dir = argv
                    .next()
                    .ok_or_else(|| AdminError::Usage("--data-dir requires a value".to_string()))?;
                data_dir = Some(PathBuf::from(dir));
            }
            flag if flag.starts_with('-') => {
                return Err(AdminError::Usage(format!("unknown argument: {flag}")));
            }
            _ if name.is_none() => name = Some(arg),
            extra => return Err(AdminError::Usage(format!("unexpected argument: {extra}"))),
        }
    }
    let data_dir =
        data_dir.ok_or_else(|| AdminError::Usage("--data-dir is required".to_string()))?;
    let need_name = || {
        name.clone()
            .ok_or_else(|| AdminError::Usage("missing user NAME".to_string()))
    };

    match action {
        Action::List => {
            if name.is_some() {
                return Err(AdminError::Usage("`user list` takes no NAME".to_string()));
            }
            for user in accounts::list(&data_dir).map_err(AdminError::Failed)? {
                println!("{user}");
            }
        }
        Action::Add => {
            let name = need_name()?;
            let password = read_password().map_err(AdminError::Failed)?;
            let user = accounts::edit(&data_dir, |reg, rng| {
                reg.add_user(&name, &password, rng, PBKDF2_SHA256_ITERATIONS)
            })
            .map_err(AdminError::Failed)?;
            println!("added {user}");
        }
        Action::Passwd => {
            let name = need_name()?;
            let password = read_password().map_err(AdminError::Failed)?;
            let user = accounts::edit(&data_dir, |reg, rng| {
                reg.set_password(&name, &password, rng, PBKDF2_SHA256_ITERATIONS)
            })
            .map_err(AdminError::Failed)?;
            println!("changed password for {user}; its devices must log in again");
        }
        Action::Remove => {
            let name = need_name()?;
            let user = accounts::edit(&data_dir, |reg, _| reg.remove_user(&name))
                .map_err(AdminError::Failed)?;
            println!(
                "removed {user}; its collection under {} was kept",
                data_dir.join("users").join(&user).display()
            );
        }
    }
    Ok(())
}

/// Reads one line from stdin. On a terminal the echo is turned off with
/// `stty` so the password is not shown or left in scrollback.
pub(crate) fn read_password() -> Result<String, String> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    if interactive {
        eprint!("password: ");
        let _ = std::io::stderr().flush();
        set_echo(false);
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if interactive {
        set_echo(true);
        eprintln!();
    }
    read.map_err(|err| format!("read password from stdin: {err}"))?;
    let password = line.strip_suffix('\n').unwrap_or(&line);
    let password = password.strip_suffix('\r').unwrap_or(password);
    if password.is_empty() {
        return Err(
            "empty password (pass it on stdin, e.g. `printf '%s\\n' \"$PW\" | ...`)".into(),
        );
    }
    Ok(password.to_string())
}

fn set_echo(on: bool) {
    let _ = Command::new("stty")
        .arg(if on { "echo" } else { "-echo" })
        .stdin(Stdio::inherit())
        .status();
}
