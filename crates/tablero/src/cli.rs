use std::{ffi::OsString, path::PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Run,
    Reload,
    Restart,
    Tui,
    /// Step the external screens' brightness through the running bar.
    Brightness {
        increase: bool,
        step: u8,
    },
    Help,
}

#[derive(Debug)]
pub(crate) struct Cli {
    pub action: Action,
    pub instance: String,
    pub config: Option<PathBuf>,
    /// The program and its arguments for `tui`.
    pub program: Vec<String>,
    /// `tui --hold`: keep the panel open after the program exits.
    pub hold: bool,
}

/// Percentage points `tablero brightness` moves by default.
pub(crate) const DEFAULT_BRIGHTNESS_STEP: u8 = 5;

pub(crate) const HELP: &str = "Usage: tablero [reload|restart] [--instance NAME] [--config PATH]\n       tablero brightness up|down [STEP] [--instance NAME]\n       tablero tui [--hold] PROGRAM [ARGS...]\n\nWithout a command, start the bar. Instance defaults to 'default'.\n  reload     Re-read the running instance's config and theme\n  restart    Replace or start the instance in the background\n  brightness Step the external screens (DDC/CI) by STEP percent, default 5\n  tui        Run a terminal program in a centered floating panel\n             --hold: Esc goes to the program; after it exits, wait for a key\n  --instance NAME  Separate named bar (e.g. dev) in this Wayland session\n  --config PATH    Optional config file; restart retains the running path\n  -h, --help       Show this help\n";

impl Cli {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut args = args.into_iter().peekable();
        let mut cli = Self {
            action: Action::Run,
            instance: "default".into(),
            config: None,
            program: Vec::new(),
            hold: false,
        };
        let mut named = false;
        let mut command = false;
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("-h" | "--help") => {
                    cli.action = Action::Help;
                    return Ok(cli);
                }
                Some("reload" | "restart") if !command => {
                    cli.action = if arg == "reload" {
                        Action::Reload
                    } else {
                        Action::Restart
                    };
                    command = true;
                }
                Some("brightness") if !command => {
                    let direction = args.next();
                    let increase = match direction.as_ref().and_then(|d| d.to_str()) {
                        Some("up") => true,
                        Some("down") => false,
                        _ => return Err("brightness requires up or down".into()),
                    };
                    let mut step = DEFAULT_BRIGHTNESS_STEP;
                    // An optional step follows; an option starts with `--`.
                    if let Some(value) = args.next_if(|v| !v.to_string_lossy().starts_with("--")) {
                        step = value
                            .to_str()
                            .and_then(|v| v.parse().ok())
                            .filter(|step| (1..=100).contains(step))
                            .ok_or("brightness step must be a whole number from 1 to 100")?;
                    }
                    cli.action = Action::Brightness { increase, step };
                    command = true;
                }
                Some("tui") if !command && !named && cli.config.is_none() => {
                    cli.action = Action::Tui;
                    let mut args = args.peekable();
                    if args.peek().is_some_and(|arg| arg == "--hold") {
                        cli.hold = true;
                        args.next();
                    }
                    cli.program = args
                        .map(|arg| {
                            arg.into_string()
                                .map_err(|arg| format!("non-UTF-8 argument {arg:?}"))
                        })
                        .collect::<Result<_, _>>()?;
                    if cli.program.is_empty() {
                        return Err("tui requires a program, e.g. tablero tui btm".into());
                    }
                    return Ok(cli);
                }
                Some("--instance") if !named => {
                    cli.instance = args
                        .next()
                        .and_then(|v| v.into_string().ok())
                        .ok_or("--instance requires a name")?;
                    if cli.instance.is_empty()
                        || cli.instance.len() > 48
                        || !cli
                            .instance
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                    {
                        return Err(
                            "instance name must be 1–48 ASCII letters, digits, '-' or '_'".into(),
                        );
                    }
                    named = true;
                }
                Some("--config") if cli.config.is_none() => {
                    let path = args
                        .next()
                        .filter(|v| !v.is_empty())
                        .ok_or("--config requires a path")?;
                    cli.config = Some(path.into());
                }
                _ => return Err(format!("unexpected argument {arg:?}; use --help")),
            }
        }
        Ok(cli)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(args: &[&str]) -> Result<Cli, String> {
        Cli::parse(args.iter().map(std::ffi::OsString::from))
    }
    #[test]
    fn defaults_and_lifecycle_commands() {
        let cli = parse(&[]).unwrap();
        assert_eq!(cli.action, Action::Run);
        assert_eq!(cli.instance, "default");
        assert_eq!(cli.config, None);
        assert_eq!(parse(&["reload"]).unwrap().action, Action::Reload);
        assert_eq!(parse(&["restart"]).unwrap().action, Action::Restart);
        assert_eq!(parse(&["--help"]).unwrap().action, Action::Help);
    }
    #[test]
    fn options_can_surround_commands() {
        let cli = parse(&["--instance", "dev", "restart", "--config", "./dev.toml"]).unwrap();
        assert_eq!(cli.action, Action::Restart);
        assert_eq!(cli.instance, "dev");
        assert_eq!(cli.config, Some("./dev.toml".into()));
    }
    #[test]
    fn malformed_arguments_are_rejected() {
        for args in [
            vec!["unknown"],
            vec!["--instance"],
            vec!["--config"],
            vec!["reload", "restart"],
            vec!["--instance", "../dev"],
            vec!["--instance", ""],
            vec!["--instance", "dev", "--instance", "other"],
            vec!["--config", ""],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
    #[test]
    fn tui_takes_the_rest_of_the_line_as_the_program() {
        let cli = parse(&["tui", "btm", "--basic", "--config", "x"]).unwrap();
        assert_eq!(cli.action, Action::Tui);
        assert_eq!(cli.program, ["btm", "--basic", "--config", "x"]);
        assert_eq!(cli.config, None);
        assert!(parse(&["tui"]).is_err());
        assert!(parse(&["reload", "tui", "btm"]).is_err());
    }

    #[test]
    fn tui_hold_is_read_only_before_the_program() {
        let cli = parse(&["tui", "--hold", "anzen", "upgrade"]).unwrap();
        assert!(cli.hold);
        assert_eq!(cli.program, ["anzen", "upgrade"]);

        let cli = parse(&["tui", "btm", "--hold"]).unwrap();
        assert!(!cli.hold);
        assert_eq!(cli.program, ["btm", "--hold"]);

        assert!(!parse(&["tui", "btm"]).unwrap().hold);
        assert!(parse(&["tui", "--hold"]).is_err());
    }

    #[test]
    fn brightness_takes_a_direction_and_an_optional_step() {
        let cli = parse(&["brightness", "up"]).unwrap();
        assert_eq!(
            cli.action,
            Action::Brightness {
                increase: true,
                step: 5
            }
        );
        let cli = parse(&["--instance", "dev", "brightness", "down", "10"]).unwrap();
        assert_eq!(
            cli.action,
            Action::Brightness {
                increase: false,
                step: 10
            }
        );
        assert_eq!(cli.instance, "dev");
        for args in [
            vec!["brightness"],
            vec!["brightness", "sideways"],
            vec!["brightness", "up", "0"],
            vec!["brightness", "up", "101"],
            vec!["brightness", "up", "-5"],
            vec!["brightness", "up", "five"],
            vec!["reload", "brightness", "up"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn config_paths_need_not_be_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let path = std::ffi::OsString::from_vec(vec![b'/', 255]);
        assert_eq!(
            Cli::parse(["--config".into(), path.clone()])
                .unwrap()
                .config,
            Some(path.into())
        );
    }
}
