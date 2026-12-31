//! Help Runner (plasma-workspace 6.8.4 `runners/helprunner/helprunner.cpp`):
//! `?` or `help` lists the runners with their first example query and
//! description; `?<name>` (three letters at least) that names one runner
//! lists its syntaxes. Picking a runner puts `?<name>` in the search
//! field, picking a syntax its example query; runners with a settings
//! page offer "Configure plugin".
//!
//! The runners and their syntaxes are those Caelum's launcher runs, as
//! each runner declares them (`addSyntax`, or a D-Bus runner's
//! `X-Plasma-Runner-Syntaxes`), with their metadata.

use super::{Act, Env, Match, Run, RunnerInfo, cr, rank};

pub static INFO: RunnerInfo = RunnerInfo {
    rank: rank::HELP,
    name: "Help Runner",
    unique: false,
    weak: false,
};

/// `KRunner::RunnerSyntax`: example queries as written (`:q:` for the
/// search term) and a description.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Syntax {
    pub queries: Vec<String>,
    pub description: String,
}

/// What the help runner reads of a runner.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Help {
    /// `pluginId()`.
    pub id: String,
    pub name: String,
    pub description: String,
    pub icon: String,
    /// `X-KDE-ConfigModule` is set.
    pub config: bool,
    /// `X-Plasma-ShowDesciptionInOverview`.
    pub show_description: bool,
    pub syntaxes: Vec<Syntax>,
}

fn syntax(queries: &[&str], description: &str) -> Syntax {
    Syntax {
        queries: queries.iter().map(|q| (*q).to_owned()).collect(),
        description: description.to_owned(),
    }
}

fn help(id: &str, name: &str, description: &str, icon: &str, syntaxes: Vec<Syntax>) -> Help {
    Help {
        id: id.into(),
        name: name.into(),
        description: description.into(),
        icon: icon.into(),
        config: false,
        show_description: false,
        syntaxes,
    }
}

/// What the runners' syntaxes depend on.
pub struct Sources<'a> {
    pub env: &'a Env,
    /// Web Search Keywords' syntaxes (preferred providers).
    pub web: Vec<Syntax>,
    /// Spell Checker's and Dictionary's example queries (trigger words).
    pub spell: Vec<String>,
    pub define: String,
}

/// The in-process runners' help, in plugin id order.
pub fn natives(s: &Sources) -> Vec<Help> {
    let calc = "Calculates the value of :q: when :q: is made up of numbers and mathematical symbols such as +, -, /, *, ! and ^.";
    let mut chars = help(
        "krunner_charrunner",
        "Special Characters",
        "Creates special characters from their hexadecimal codes",
        "accessories-character-map",
        vec![syntax(
            &["#:q:"],
            "Creates Characters from :q: if it is a hexadecimal code or defined alias.",
        )],
    );
    chars.config = true;
    let mut dictionary = help(
        "krunner_dictionary",
        "Dictionary",
        "Define words",
        "accessories-dictionary",
        vec![syntax(
            &[&format!("{}:q:", s.define)],
            "Finds the definition of :q:.",
        )],
    );
    dictionary.config = true;
    let mut kill = help(
        "krunner_kill",
        "Terminate Applications",
        "Stop applications that are currently running",
        "application-exit",
        vec![syntax(
            &["kill :q:"],
            "Terminate running applications whose names match the query.",
        )],
    );
    kill.config = true;
    // Hybrid sleep has no Caelum action and screen brightness is left to
    // the brightness work, so their syntaxes are not declared.
    let mut power_syntaxes = vec![syntax(
        &["suspend"],
        "Lists system suspend (e.g. sleep, hibernate) options and allows them to be activated",
    )];
    if s.env.can_sleep {
        power_syntaxes.push(syntax(&["sleep", "to ram"], "Suspends the system to RAM"));
    }
    if s.env.can_hibernate {
        power_syntaxes.push(syntax(
            &["hibernate", "to disk"],
            "Suspends the system to disk",
        ));
    }
    let mut power = help(
        "krunner_powerdevil",
        "Power",
        "Basic Power Management Operations",
        "preferences-system-power-management",
        power_syntaxes,
    );
    power.show_description = true;
    // Save Session and Switch User are not offered (`session.rs`).
    let mut session_syntaxes = vec![syntax(
        &["logout", "log out"],
        "Logs out, exiting the current desktop session",
    )];
    if s.env.can_shut_down {
        session_syntaxes.push(syntax(
            &["shutdown", "shut down", "power", "poweroff", "power off"],
            "Turns off the computer",
        ));
    }
    if s.env.can_restart {
        session_syntaxes.push(syntax(&["restart", "reboot"], "Reboots the computer"));
    }
    session_syntaxes.push(syntax(
        &["lock", "lock screen"],
        "Locks the current sessions and starts the screen saver",
    ));
    let mut sessions = help(
        "krunner_sessions",
        "Desktop Sessions",
        "Fast user switching",
        "system-switch-user",
        session_syntaxes,
    );
    sessions.show_description = true;
    let spell_queries: Vec<&str> = s.spell.iter().map(String::as_str).collect();
    let mut spell = help(
        "krunner_spellcheck",
        "Spell Checker",
        "Check the spelling of a word",
        "tools-check-spelling",
        vec![syntax(&spell_queries, "Checks the spelling of :q:.")],
    );
    spell.config = true;
    let mut web = help(
        "krunner_webshortcuts",
        "Web Search Keywords",
        "Search the web using keywords",
        "internet-web-browser",
        s.web.clone(),
    );
    web.config = true;
    vec![
        help(
            "calculator",
            "Calculator",
            "Calculate expressions",
            "accessories-calculator",
            vec![
                syntax(&[":q:"], calc),
                syntax(&["=:q:"], calc),
                syntax(&[":q:="], calc),
                syntax(&["sqrt(4)"], "Enter a common math function"),
            ],
        ),
        help(
            "krunner_appstream",
            "Software Center",
            "Lets you find software",
            "applications-other",
            vec![syntax(
                &[":q:"],
                "Looks for non-installed components according to :q:",
            )],
        ),
        help(
            "krunner_bookmarksrunner",
            "Bookmarks",
            "Find and open bookmarks",
            "bookmarks",
            vec![
                syntax(&[":q:"], "Finds web browser bookmarks matching :q:."),
                syntax(&["bookmarks"], "List all web browser bookmarks"),
            ],
        ),
        chars,
        help(
            "krunner_colors",
            "Colors",
            "Display hex colors, rgb color triplets, and SVG color names",
            "color-picker",
            vec![
                syntax(
                    &[":q:"],
                    "Displays the value of :q: as a color when :q: is a hexadecimal color (e.g. #FF00FF) or an SVG named color.",
                ),
                syntax(
                    &["rgb(:q:)"],
                    "Displays the value of :q: as a color when :q: is an RGB color triplet (e.g. 255,255,255).",
                ),
                syntax(
                    &["rgba(:q:)"],
                    "Displays the value of :q: as a color with alpha channel when :q: is an RGBA color quadruplet (e.g. 255,255,255,255).",
                ),
            ],
        ),
        dictionary,
        help(
            "krunner_keys",
            "Global Shortcuts",
            "Find global shortcuts and perform their associated actions",
            "configure-shortcuts",
            vec![syntax(
                &[":q:"],
                "Finds shortcuts with names or descriptions matching :q: or gets the name of a shortcut",
            )],
        ),
        kill,
        help(
            "krunner_konsoleprofiles",
            "Konsole Profiles",
            "Matches Konsole Profiles",
            "utilities-terminal",
            vec![
                syntax(
                    &[":q:", "konsole :q:"],
                    "Finds Konsole profiles matching :q:.",
                ),
                syntax(
                    &["konsole"],
                    "Lists all the Konsole profiles in your account.",
                ),
            ],
        ),
        help(
            "krunner_placesrunner",
            "Places",
            "Open devices and folder bookmarks",
            "user-home",
            vec![
                syntax(&["places"], "Lists all file manager locations"),
                syntax(&[":q:"], "Finds file manager locations that match :q:"),
            ],
        ),
        power,
        help(
            "krunner_recentdocuments",
            "Recent Files",
            "",
            "document-open-recent",
            vec![syntax(
                &[":q:"],
                "Looks for documents recently used with names matching :q:.",
            )],
        ),
        help(
            "krunner_services",
            "Applications",
            "Find applications, control panels and services",
            "applications-other",
            vec![syntax(
                &[":q:"],
                "Finds applications whose name or description match :q:",
            )],
        ),
        sessions,
        help(
            "krunner_shell",
            "Command Line",
            "Executes shell commands",
            "system-run",
            vec![syntax(
                &[":q:"],
                "Finds commands that match :q:, using common shell syntax",
            )],
        ),
        spell,
        help(
            "krunner_systemsettings",
            "System Settings",
            "Find system settings and system information modules",
            "systemsettings",
            vec![syntax(
                &[":q:"],
                "Finds system settings modules whose names or descriptions match :q:",
            )],
        ),
        web,
        help(
            "locations",
            "Locations",
            "File and URL opener",
            "system-file-manager",
            vec![syntax(
                &[":q:"],
                "Finds local directories and files, network locations and Internet sites with paths matching :q:.",
            )],
        ),
        help(
            "org.kde.datetime",
            "Date and Time",
            "The current date and time, locally or in any timezone",
            "clock",
            vec![
                syntax(&["date"], "Displays the current date"),
                syntax(&["time"], "Displays the current time"),
                syntax(
                    &["date <timezone>"],
                    "Displays the current date and difference to system date in a given timezone",
                ),
                syntax(
                    &["time <timezone>"],
                    "Displays the current time and difference to system time in a given timezone",
                ),
                syntax(
                    &["<time> <timezone> in <timezone>"],
                    "Converts the time from the first timezone to the second timezone. If only one time zone is given, the other will be the system time zone. If no date or time is given, it will be the current date and time.",
                ),
            ],
        ),
        help(
            "unitconverter",
            "Unit Converter",
            "Convert values to different units",
            "accessories-calculator",
            vec![syntax(
                &[":q:"],
                "Converts the value of :q: when :q: is made up of value unit [>, to, as, in] unit.You can use the Unit converter applet to find all available units.",
            )],
        ),
    ]
}

/// `RunnerSyntaxPrivate::prepareExampleQueries`.
fn example(q: &str) -> String {
    q.replace(":q:", "<search term>")
}

/// `QString::toHtmlEscaped`.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The trigger words `help` and `?` as `setTriggerWords` makes them: the
/// pattern `^help|\?` (`help` at the start, or `?` anywhere) and at least
/// one character.
pub fn triggered(term: &str) -> bool {
    term.starts_with("help") || term.contains('?')
}

/// `HelpRunner::match` over the other runners that declare syntaxes.
pub fn run(term: &str, runners: impl FnOnce() -> Vec<Help>, out: &mut Vec<Match>) {
    if !triggered(term) {
        return;
    }
    // `context.query().remove(matchRegex())`.
    let query = term.strip_prefix("help").unwrap_or(term).replace('?', "");
    let q = query.to_lowercase();
    let runners: Vec<Help> = runners()
        .into_iter()
        .filter(|r| !r.syntaxes.is_empty())
        .collect();
    let matching: Vec<&Help> = runners
        .iter()
        .filter(|r| {
            q.is_empty() || r.id.to_lowercase().contains(&q) || r.name.to_lowercase().contains(&q)
        })
        .collect();
    let extended = matching.len() == 1 && query.encode_utf16().count() >= 3;
    for r in matching {
        if extended {
            for (i, s) in r.syntaxes.iter().enumerate() {
                let mut text = String::from("<b>");
                for e in &s.queries {
                    text.push_str(&escape(&example(e)));
                    text.push_str("<br>");
                }
                text.push_str("</b>");
                text.push_str(&escape(&s.description));
                // `setData` of the first example query, which becomes the id.
                let query = s.queries.first().map(|e| example(e)).unwrap_or_default();
                out.push(Match {
                    info: &INFO,
                    id: query.clone(),
                    text,
                    subtext: String::new(),
                    icon: r.icon.clone(),
                    category: r.name.clone(),
                    category_relevance: cr::MODERATE,
                    // `1 / i` in float: the syntaxes keep their order.
                    relevance: f64::from(1.0 / (i + 1) as f32),
                    run: Run::Query(query),
                    actions: Vec::new(),
                    app: None,
                    multiline: true,
                    image: None,
                });
            }
        } else {
            let (text, subtext) = if r.show_description {
                (r.description.clone(), String::new())
            } else {
                let first = r.syntaxes[0].queries.first().map(|e| example(e));
                (first.unwrap_or_default(), r.description.clone())
            };
            let actions = if r.config {
                vec![Act {
                    text: "Configure plugin".into(),
                    icon: "configure-symbolic".into(),
                    run: Run::Exec {
                        env: Vec::new(),
                        argv: vec![
                            "systemsettings".into(),
                            "kcm_plasmasearch".into(),
                            "--args".into(),
                            r.id.clone(),
                        ],
                        terminal: false,
                    },
                }]
            } else {
                Vec::new()
            };
            out.push(Match {
                info: &INFO,
                id: String::new(),
                text,
                subtext,
                icon: r.icon.clone(),
                category: String::new(),
                category_relevance: cr::LOW,
                relevance: 0.7,
                run: Run::Query(format!("?{}", r.name)),
                actions,
                app: None,
                multiline: false,
                image: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env {
            can_sleep: true,
            can_hibernate: false,
            can_restart: true,
            can_shut_down: true,
        }
    }

    fn list() -> Vec<Help> {
        natives(&Sources {
            env: &env(),
            web: vec![syntax(
                &["duckduckgo::q:"],
                "Opens \"DuckDuckGo\" in a web browser with the query :q:.",
            )],
            spell: vec!["spell :q:".into()],
            define: "define ".into(),
        })
    }

    fn run_on(term: &str) -> Vec<Match> {
        let mut out = Vec::new();
        run(term, list, &mut out);
        out
    }

    #[test]
    fn question_mark_lists_every_runner() {
        let all = run_on("?");
        assert_eq!(all.len(), list().len());
        assert_eq!(run_on("help").len(), all.len());
        let calc = all
            .iter()
            .find(|m| m.icon == "accessories-calculator" && m.subtext == "Calculate expressions")
            .unwrap();
        assert_eq!(calc.text, "<search term>");
        assert_eq!(
            (calc.category_relevance, calc.category()),
            (30, "Help Runner")
        );
        assert_eq!(calc.run, Run::Query("?Calculator".into()));
        assert!(calc.actions.is_empty());
        // Sessions and Power show their description instead.
        assert!(
            all.iter()
                .any(|m| m.text == "Fast user switching" && m.subtext.is_empty())
        );
        // A runner with a settings page offers it.
        let kill = all.iter().find(|m| m.text == "kill <search term>").unwrap();
        assert_eq!(kill.actions[0].text, "Configure plugin");
        assert_eq!(
            kill.actions[0].run,
            Run::Exec {
                env: Vec::new(),
                argv: [
                    "systemsettings",
                    "kcm_plasmasearch",
                    "--args",
                    "krunner_kill"
                ]
                .map(String::from)
                .to_vec(),
                terminal: false
            }
        );
        // `help` counts only at the start; `Help` and `?`-less text do not.
        assert!(run_on("Help").is_empty());
        assert!(run_on("calc").is_empty());
    }

    #[test]
    fn one_runner_named_shows_its_syntaxes() {
        let calc = run_on("?calc");
        assert_eq!(calc.len(), 4);
        assert!(
            calc.iter()
                .all(|m| m.multiline && m.category() == "Calculator" && m.category_relevance == 50)
        );
        assert_eq!(
            calc[0].text,
            "<b>&lt;search term&gt;<br></b>Calculates the value of :q: when :q: is made up of numbers and mathematical symbols such as +, -, /, *, ! and ^."
        );
        assert_eq!(calc[1].relevance, 0.5);
        assert_eq!(calc[1].run, Run::Query("=<search term>".into()));
        assert_eq!(calc[1].id, "=<search term>");
        assert_eq!(calc[3].run, Run::Query("sqrt(4)".into()));
        // Several example queries, one per line.
        let konsole = run_on("konsole?");
        assert_eq!(
            konsole[0].text,
            "<b>&lt;search term&gt;<br>konsole &lt;search term&gt;<br></b>Finds Konsole profiles matching :q:."
        );
        // Fewer than three letters, or two runners: the plain list.
        assert!(run_on("?ca").iter().all(|m| !m.multiline));
        assert!(run_on("?krunner_s").len() > 1);
        // "help calc" keeps its space, which no runner's id or name has.
        assert!(run_on("help calc").is_empty());
    }

    #[test]
    fn syntaxes_follow_what_caelum_offers() {
        let power = list()
            .into_iter()
            .find(|h| h.id == "krunner_powerdevil")
            .unwrap();
        assert_eq!(
            power
                .syntaxes
                .iter()
                .map(|s| s.queries[0].as_str())
                .collect::<Vec<_>>(),
            ["suspend", "sleep"]
        );
        let sessions = list()
            .into_iter()
            .find(|h| h.id == "krunner_sessions")
            .unwrap();
        assert_eq!(sessions.syntaxes.len(), 4);
        let dict = run_on("?dictionary");
        assert_eq!(
            dict[0].text,
            "<b>define &lt;search term&gt;<br></b>Finds the definition of :q:."
        );
    }
}
