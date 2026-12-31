//! Command Line (plasma-workspace `runners/shell/shellrunner.cpp`): a
//! query whose words are `VAR=x` settings and then a program in `$PATH`
//! offers "Run <query>". Its id is `exec://` and the command, the same id
//! the Applications runner gives an application with that command line, so
//! the application wins (this runner's results are weak).

use super::{Act, Match, Run, RunnerInfo, cr, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::SHELL,
    name: "Command Line",
    unique: true,
    weak: true,
};

/// `KShell::splitArgs` for the common cases: words split on blanks, with
/// single and double quotes and backslash escapes. `None` on an unclosed
/// quote (KShell reports an error).
pub fn split_args(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            '\'' => {
                have = true;
                loop {
                    match it.next()? {
                        '\'' => break,
                        x => cur.push(x),
                    }
                }
            }
            '"' => {
                have = true;
                loop {
                    match it.next()? {
                        '"' => break,
                        '\\' => match it.next()? {
                            x @ ('"' | '\\' | '$' | '`') => cur.push(x),
                            x => {
                                cur.push('\\');
                                cur.push(x);
                            }
                        },
                        x => cur.push(x),
                    }
                }
            }
            '\\' => {
                have = true;
                cur.push(it.next()?);
            }
            x => {
                have = true;
                cur.push(x);
            }
        }
    }
    if have {
        out.push(cur);
    }
    Some(out)
}

/// `KShell::quoteArg`.
pub fn quote_arg(a: &str) -> String {
    if a.is_empty() {
        return "''".into();
    }
    if a.chars().any(|c| " \t\n|&;<>()$`\\\"'*?[#~=%".contains(c)) {
        return format!("'{}'", a.replace('\'', "'\\''"));
    }
    a.to_owned()
}

/// `~` and `~/…` expanded (`KShell::tildeExpand`).
pub fn tilde(s: &str) -> String {
    if (s == "~" || s.starts_with("~/"))
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}{}", &s[1..]);
    }
    s.to_owned()
}

/// `parseShellCommand`: the settings and the resolved command.
fn parse(query: &str) -> Option<(Vec<String>, Vec<String>)> {
    let split = split_args(query)?;
    let mut env = Vec::new();
    for (i, entry) in split.iter().enumerate() {
        if let Some(path) = crate::apps::find_program(&tilde(entry)) {
            let mut argv = vec![path.to_string_lossy().into_owned()];
            argv.extend(split[i + 1..].iter().cloned());
            return Some((env, argv));
        }
        let mut kv = entry.splitn(2, '=');
        if matches!((kv.next(), kv.next()), (Some(k), Some(v)) if !k.is_empty() && !v.is_empty()) {
            env.push(entry.clone());
        } else {
            return None;
        }
    }
    None
}

pub fn run(query: &str, out: &mut Vec<Match>) {
    let Some((env, argv)) = parse(query) else {
        return;
    };
    let command = argv
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    out.push(Match {
        info: &INFO,
        id: format!("exec://{command}"),
        text: format!("Run {query}"),
        subtext: String::new(),
        icon: "system-run".into(),
        category: String::new(),
        category_relevance: cr::HIGHEST,
        relevance: 0.7,
        // `CommandLauncherJob(query)`: the shell runs the query as typed.
        run: Run::Exec {
            env: Vec::new(),
            argv: vec!["/bin/sh".into(), "-c".into(), query.to_owned()],
            terminal: false,
        },
        actions: vec![Act {
            text: "Run in Terminal Window".into(),
            icon: "utilities-terminal".into(),
            run: Run::Exec {
                env,
                argv,
                terminal: true,
            },
        }],
        app: None,
        multiline: false,
        image: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_quotes() {
        assert_eq!(
            split_args(r#"FOO=1 ls "a b" 'c d' e\ f"#).unwrap(),
            ["FOO=1", "ls", "a b", "c d", "e f"]
        );
        assert!(split_args("ls 'open").is_none());
        assert_eq!(quote_arg("a b"), "'a b'");
        assert_eq!(quote_arg("plain"), "plain");
    }

    #[test]
    fn settings_then_a_program() {
        let (env, argv) = parse("LANG=C sh -c true").unwrap();
        assert_eq!(env, ["LANG=C"]);
        assert!(argv[0].ends_with("/sh"));
        assert_eq!(&argv[1..], ["-c", "true"]);
        assert!(parse("notaprogram-xyz").is_none());
        assert!(parse("A=1").is_none());
    }
}
