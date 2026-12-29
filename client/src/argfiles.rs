//! Expand Clikt argument files once in the caller's working directory.

use crate::protocol::FRAME;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;

const MAX_FILES: usize = 64;
const MAX_TOKENS: usize = 65_536;
type Failure = (u8, String);

/// Expand root and command arguments, preserving option values and literal text.
///
/// # Errors
/// Returns the CLI exit code and complete diagnostic for an unreadable or invalid file.
pub fn expand(mut arguments: Vec<String>) -> Result<Vec<String>, Failure> {
    if !arguments
        .iter()
        .any(|arg| arg.starts_with('@') || arg == "--")
    {
        return Ok(arguments);
    }

    let mut budget = Budget {
        files: 0,
        bytes: FRAME,
        tokens: MAX_TOKENS,
    };
    let mut output = Vec::new();
    let mut root = true;
    let mut value = false;
    arguments.reverse();
    while let Some(mut arg) = arguments.pop() {
        if value {
            value = false;
        } else if root && matches!(arg.as_str(), "-h" | "--help" | "--version") {
            output.push(arg);
            break;
        } else if arg == "--"
            && root
            && arguments
                .last()
                .and_then(|next| crate::cli_subcommand(next))
                .is_some()
        {
            // A subcommand starts a fresh Clikt parser, even after a root terminator.
            continue;
        } else if arg == "--" || (root && arg == "daemon") {
            if arg == "daemon" && budget.files > 0 {
                return Err((
                    2,
                    "Invoke daemon commands directly outside argument files.\n".into(),
                ));
            }
            output.push(arg);
            output.extend(arguments.into_iter().rev());
            break;
        } else if arg.starts_with("@@") {
            arg.remove(0);
        } else if let Some(path) = arg.strip_prefix('@') {
            let words = budget.load(path, root)?;
            arguments.extend(words.into_iter().rev());
            continue;
        } else if arg.starts_with('-') {
            value = takes_value(&arg);
        } else {
            root = false;
        }
        output.push(arg);
    }
    Ok(output)
}

fn takes_value(arg: &str) -> bool {
    arg == "-p"
        || (arg.starts_with("--")
            && !arg.contains('=')
            && !matches!(
                arg,
                "--standalone"
                    | "--version"
                    | "--help"
                    | "--json"
                    | "--gone"
                    | "--include-disabled"
                    | "--include-bounds"
                    | "--compact"
                    | "--stdin"
                    | "--record"
            ))
}

struct Budget {
    files: usize,
    bytes: usize,
    tokens: usize,
}

impl Budget {
    fn load(&mut self, path: &str, root: bool) -> Result<Vec<String>, Failure> {
        if self.files == MAX_FILES {
            return Err((
                2,
                format!("Argument file expansion exceeds {MAX_FILES} files\n"),
            ));
        }
        self.files += 1;
        let bytes = read_file(path, self.bytes).map_err(|error| {
            let code = if root { 1 } else { 2 };
            let message = if error.kind() == io::ErrorKind::NotFound {
                format!("{path} not found\n")
            } else {
                format!("Cannot read argument file {path}: {error}\n")
            };
            (code, message)
        })?;
        self.bytes = self
            .bytes
            .checked_sub(bytes.len())
            .ok_or_else(|| (2, "Argument files exceed 8 MiB\n".into()))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| (2, format!("Invalid UTF-8 in argument file {path}\n")))?;
        tokenize(path, text, &mut self.tokens)
    }
}

fn read_file(path: &str, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn tokenize(path: &str, text: &str, remaining: &mut usize) -> Result<Vec<String>, Failure> {
    let mut words = Vec::new();
    let mut finish = |word: &mut String| -> Result<(), Failure> {
        *remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| (2, format!("Argument files exceed {MAX_TOKENS} tokens\n")))?;
        words.push(std::mem::take(word));
        Ok(())
    };
    let invalid = |reason: &str| {
        let line = text.bytes().filter(|&b| b == b'\n').count();
        (
            2,
            format!("incorrect format in file {path} line {line}: {reason}\n"),
        )
    };
    let mut word = String::new();
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                None => return Err(invalid("file ends with \\")),
                Some('\r' | '\n') => while chars.next_if(|c| c.is_whitespace()).is_some() {},
                Some(escaped) => word.push(escaped),
            },
            _ if quote == Some(ch) => {
                // In Clikt a closing quote ends the word, even before another non-space.
                finish(&mut word)?;
                quote = None;
            }
            _ if quote.is_some() => word.push(ch),
            '"' | '\'' => quote = Some(ch),
            '#' => {
                chars.find(|&c| c == '\n');
                if !word.is_empty() {
                    finish(&mut word)?;
                }
            }
            _ if ch.is_whitespace() => {
                if !word.is_empty() {
                    finish(&mut word)?;
                }
            }
            _ => word.push(ch),
        }
    }
    if quote.is_some() {
        return Err(invalid("unclosed quote"));
    }
    if !word.is_empty() {
        finish(&mut word)?;
    }
    Ok(words)
}

#[cfg(test)]
mod tests;
