//! Line sources for the REPL and interviews: rustyline on a TTY, plain
//! stdin when piped, and a scripted source for tests.

use std::collections::VecDeque;
use std::io::{BufRead, IsTerminal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadResult {
    Line(String),
    Interrupted,
    Eof,
}

pub trait LineSource {
    fn read_line(&mut self, prompt: &str) -> ReadResult;
}

pub struct RustylineSource {
    ed: rustyline::DefaultEditor,
}

impl RustylineSource {
    pub fn new() -> rustyline::Result<Self> {
        Ok(RustylineSource {
            ed: rustyline::DefaultEditor::new()?,
        })
    }
}

impl LineSource for RustylineSource {
    fn read_line(&mut self, prompt: &str) -> ReadResult {
        match self.ed.readline(prompt) {
            Ok(l) => {
                if !l.trim().is_empty() {
                    let _ = self.ed.add_history_entry(l.as_str());
                }
                ReadResult::Line(l)
            }
            Err(rustyline::error::ReadlineError::Interrupted) => ReadResult::Interrupted,
            Err(_) => ReadResult::Eof,
        }
    }
}

/// Piped stdin: prints the prompt, reads one line. `^C` on a line by itself
/// is treated as an interrupt (for scripted sessions).
pub struct StdinSource {
    echo: bool,
}

impl StdinSource {
    pub fn new(echo: bool) -> Self {
        StdinSource { echo }
    }
}

impl LineSource for StdinSource {
    fn read_line(&mut self, prompt: &str) -> ReadResult {
        use std::io::Write;
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        match std::io::stdin().lock().read_line(&mut s) {
            Ok(0) | Err(_) => ReadResult::Eof,
            Ok(_) => {
                let l = s.trim_end_matches(['\n', '\r']).to_string();
                if self.echo {
                    println!("{l}");
                }
                if l == "^C" {
                    ReadResult::Interrupted
                } else {
                    ReadResult::Line(l)
                }
            }
        }
    }
}

pub fn stdin_is_tty() -> bool {
    std::io::stdin().is_terminal()
}

/// Scripted lines for tests.
#[derive(Debug, Default)]
pub struct ScriptedSource {
    pub lines: VecDeque<ReadResult>,
    pub prompts: Vec<String>,
}

impl ScriptedSource {
    pub fn new(lines: &[&str]) -> Self {
        ScriptedSource {
            lines: lines
                .iter()
                .map(|l| {
                    if *l == "^C" {
                        ReadResult::Interrupted
                    } else {
                        ReadResult::Line(l.to_string())
                    }
                })
                .collect(),
            prompts: vec![],
        }
    }
}

impl LineSource for ScriptedSource {
    fn read_line(&mut self, prompt: &str) -> ReadResult {
        self.prompts.push(prompt.to_string());
        self.lines.pop_front().unwrap_or(ReadResult::Eof)
    }
}

pub const HELP: &str = "commands:
  /bad [reason]   report a bad result (runs a short interview)
  /compact        summarize older turns to free context (also automatic)
  /help           this help
  /skip           (during an interview) skip a question
  /abort          (during an interview) stop the interview
  /exit           quit (Ctrl-D also works)";
