use serde::Deserialize;
use zed_extension_api::{
    self as zed, settings::ContextServerSettings, ContextServerId, Project, Result, SlashCommand,
    SlashCommandArgumentCompletion, SlashCommandOutput, SlashCommandOutputSection, Worktree,
};

struct ZedThreadsExtension;

#[derive(Deserialize)]
struct ContextSettings {
    launcher_path: Option<String>,
}

fn default_launcher_command(subcommand: &str) -> (String, Vec<String>) {
    (
        "/bin/sh".to_string(),
        vec![
            "-c".to_string(),
            format!("exec \"$HOME/.local/share/zed-threads/bin/zed-threads-launch\" {subcommand}"),
        ],
    )
}

impl zed::Extension for ZedThreadsExtension {
    fn new() -> Self {
        Self
    }

    fn context_server_command(
        &mut self,
        context_server_id: &ContextServerId,
        project: &Project,
    ) -> Result<zed::Command> {
        let configured_launcher =
            ContextServerSettings::for_project(context_server_id.as_ref(), project)
                .ok()
                .and_then(|s| s.settings)
                .and_then(|val| serde_json::from_value::<ContextSettings>(val).ok())
                .and_then(|cfg| cfg.launcher_path)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

        if let Some(launcher) = configured_launcher {
            return Ok(zed::Command {
                command: launcher,
                args: vec!["mcp".to_string()],
                env: vec![],
            });
        }

        // /bin/sh is absolute (required by Zed's MCP validation) and expands $HOME outside WASI.
        let (command, args) = default_launcher_command("mcp");
        Ok(zed::Command {
            command,
            args,
            env: vec![],
        })
    }

    fn complete_slash_command_argument(
        &self,
        command: SlashCommand,
        _args: Vec<String>,
    ) -> Result<Vec<SlashCommandArgumentCompletion>> {
        if command.name != "threads" {
            return Ok(vec![]);
        }
        let items = [
            ("ls", "List managed sessions"),
            ("create", "Create a new agent session"),
            ("send", "Send a prompt to an existing session"),
            ("logs", "Show recent output from a session"),
            (
                "attach",
                "Show a snapshot of a session (use terminal for live attach)",
            ),
            ("approvals", "List pending human approvals"),
            ("delete", "Delete a managed session"),
        ];
        Ok(items
            .into_iter()
            .map(|(verb, label)| SlashCommandArgumentCompletion {
                label: format!("{verb} - {label}"),
                new_text: format!("{verb} "),
                run_command: verb == "ls" || verb == "approvals",
            })
            .collect())
    }

    fn run_slash_command(
        &self,
        command: SlashCommand,
        args: Vec<String>,
        worktree: Option<&Worktree>,
    ) -> Result<SlashCommandOutput> {
        if command.name != "threads" {
            return Err(format!("unknown slash command: {}", command.name));
        }

        let effective_args: Vec<String> = if args.is_empty() {
            vec!["ls".to_string()]
        } else {
            args
        };

        let mut cmd = zed::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exec \"$HOME/.local/share/zed-threads/bin/zed-threads-launch\" \"$@\"")
            .arg("zed-threads-launch")
            .args(effective_args)
            .env("ZED_THREADS_SLASH_CMD", "1");

        if let Some(wt) = worktree {
            cmd = cmd.env("ZED_THREADS_WORKTREE", wt.root_path());
        }

        let out = cmd.output()?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let text = match out.status {
            Some(0) => {
                if stdout.trim().is_empty() {
                    "(ok)\n".to_string()
                } else {
                    stdout
                }
            }
            Some(code) => format!("exit {code}\n{stdout}{stderr}"),
            None => format!("terminated\n{stdout}{stderr}"),
        };

        let len = text.len();
        Ok(SlashCommandOutput {
            text,
            sections: vec![SlashCommandOutputSection {
                range: (0..len).into(),
                label: "Zed Threads".to_string(),
            }],
        })
    }
}

zed::register_extension!(ZedThreadsExtension);
