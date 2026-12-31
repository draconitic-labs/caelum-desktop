//! Terminate Applications (plasma-workspace `runners/kill/killrunner.cpp`):
//! `kill <name>` lists the processes whose name contains `<name>`. Enter
//! sends SIGKILL, as the runner does; the actions offer SIGTERM and
//! SIGKILL.

use super::{Act, Match, Run, RunnerInfo, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::KILL,
    name: "Terminate Applications",
    unique: false,
    weak: false,
};

pub fn run(term: &str, out: &mut Vec<Match>) {
    let trigger = "kill ";
    if !term.starts_with(trigger) || super::letters(term) < super::letters(trigger) + 2 {
        return;
    }
    let want = term[trigger.len()..].to_lowercase();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return;
    };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(name) = std::fs::read_to_string(e.path().join("comm")) else {
            continue;
        };
        let name = name.trim_end().to_owned();
        if !name.to_lowercase().contains(&want) {
            continue;
        }
        let act = |text: &str, icon: &str, signal: i32| Act {
            text: text.into(),
            icon: icon.into(),
            run: Run::Kill { pid, signal },
        };
        out.push(Match {
            info: &INFO,
            id: String::new(),
            text: format!("Terminate {name}"),
            subtext: format!("Process ID: {pid}"),
            icon: "application-exit".into(),
            category: String::new(),
            category_relevance: super::cr::MODERATE,
            relevance: if name.to_lowercase() == want {
                1.0
            } else {
                9.0
            },
            run: Run::Kill { pid, signal: 9 },
            actions: vec![
                act("Send SIGTERM", "application-exit", 15),
                act("Send SIGKILL", "process-stop", 9),
            ],
            app: None,
            multiline: false,
            image: None,
        });
    }
}
