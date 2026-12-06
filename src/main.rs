mod cli;
mod scan;

use std::cmp::Reverse;
use std::env;
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitCode;

use cli::{Command, Options, ParseError};
use scan::{Entry, EntryKind};

fn main() -> ExitCode {
    let mut args = env::args_os();
    let program = args.next().unwrap_or_else(|| "duq".into());
    match cli::parse(args) {
        Ok(Command::Help) => cli::print_help(&program),
        Ok(Command::Version) => println!("{}", cli::VERSION),
        Ok(Command::List { target, options }) => {
            let entries = match scan::list(&target, options.filter) {
                Ok(entries) => entries,
                Err(error) => {
                    eprintln!("Error: {error}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(error) = print_entries(entries, &options) {
                eprintln!("Error: cannot write output: {error}");
                return ExitCode::FAILURE;
            }
        }
        Err(ParseError::Usage(error)) => {
            let name = Path::new(&program).file_name().unwrap_or(&program);
            eprintln!("{}: {error}", name.to_string_lossy());
            cli::print_help(&program);
            return ExitCode::FAILURE;
        }
        Err(ParseError::Filter(error)) => {
            eprintln!("Error: {error}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn print_entries(mut entries: Vec<Entry>, options: &Options) -> io::Result<()> {
    if let Some(minimum_size) = options.minimum_size {
        entries.retain(|entry| entry.size >= u128::from(minimum_size));
    }
    if entries.is_empty() {
        return Ok(());
    }

    // Keep ties in the order read from the root, regardless of task finish order.
    if options.reverse {
        entries.sort_unstable_by_key(|entry| (Reverse(entry.size), entry.index));
    } else {
        entries.sort_unstable_by_key(|entry| (entry.size, entry.index));
    }

    let total = entries.iter().map(|entry| entry.size).sum();
    let total = format_size(total, options.units);
    let entries = match options.max_lines {
        Some(max_lines) => &entries[entries.len().saturating_sub(max_lines)..],
        None => &entries[..],
    };
    let sizes: Vec<_> = entries
        .iter()
        .map(|entry| format_size(entry.size, options.units))
        .collect();
    let width = sizes.iter().map(String::len).fold(total.len(), usize::max);

    let mut output = BufWriter::new(io::stdout().lock());
    for (entry, size) in entries.iter().zip(sizes) {
        write!(output, "{size:>width$} ")?;
        output.write_all(entry.name.as_bytes())?;
        match &entry.kind {
            EntryKind::Directory => output.write_all(b"/")?,
            EntryKind::Symlink(target) => {
                output.write_all(b" -> ")?;
                output.write_all(target.as_os_str().as_bytes())?;
            }
            EntryKind::File => {}
        }
        output.write_all(b"\n")?;
    }
    writeln!(output, "{total:>width$} total")?;
    output.flush()
}

fn format_size(size: u128, units: bool) -> String {
    if !units {
        return size.to_string();
    }

    let mut scaled = size as f64;
    let mut unit = 'B';
    for next in "KMGTPEZY".chars() {
        if scaled < 1024.0 {
            break;
        }
        unit = next;
        scaled /= 1024.0;
    }

    let mut number = format!("{scaled:.3}");
    let length = number.trim_end_matches('0').trim_end_matches('.').len();
    number.truncate(length);
    number.push(unit);
    number
}
