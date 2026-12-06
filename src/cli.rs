use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

const LONG_OPTIONS: [(&[u8], u8); 12] = [
    (b"help", b'h'),
    (b"version", b'v'),
    (b"units", b'u'),
    (b"reverse", b'r'),
    (b"files-only", b'f'),
    (b"directories-only", b'd'),
    (b"max-lines", b'n'),
    (b"bytes", b'B'),
    (b"kilobytes", b'K'),
    (b"megabytes", b'M'),
    (b"gigabytes", b'G'),
    (b"terabytes", b'T'),
];

const HELP: &str = "Disk usage analyzer with sorted file and directory sizes.

  TARGET     Directory or file to list. Defaults to current directory.

Options:
  -h, --help              Display this help message and exit.
  -v, --version           Display version information and exit.
  -u, --units             Display sizes with units (B, K, M, G, T) with up to 3 decimal places.
  -r, --reverse           Reverse sorting order (display from largest to smallest).
  -f, --files-only        Discard directories; consider only files and symlinks.
  -d, --directories-only  Discard files and symlinks; consider only directories.
  -n <N>, --max-lines <N> Print up to N largest entries (smallest with -r), plus the total.
  -B <N>, --bytes <N>     Filter out entries smaller than N Bytes.
  -K <X>, --kilobytes <X> Filter out entries smaller than X Kilobytes.
  -M <X>, --megabytes <X> Filter out entries smaller than X Megabytes.
  -G <X>, --gigabytes <X> Filter out entries smaller than X Gigabytes.
  -T <X>, --terabytes <X> Filter out entries smaller than X Terabytes.

Notes:
  - Specify only one of -B, -K, -M, -G, or -T options.
  - Cannot combine -f and -d options.";

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EntryFilter {
    #[default]
    All,
    Files,
    Directories,
}

#[derive(Default)]
pub(crate) struct Options {
    pub(crate) filter: EntryFilter,
    pub(crate) max_lines: Option<usize>,
    pub(crate) minimum_size: Option<u64>,
    pub(crate) reverse: bool,
    pub(crate) units: bool,
}

pub(crate) enum Command {
    Help,
    Version,
    List { target: PathBuf, options: Options },
}

pub(crate) enum ParseError {
    Usage(String),
    Filter(String),
}

pub(crate) fn print_help(program: &OsStr) {
    println!(
        "Usage: {} [OPTION] [TARGET]\n{HELP}",
        program.to_string_lossy()
    );
}

pub(crate) fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Command, ParseError> {
    let mut options = Options::default();
    let mut target = None;
    let posix_mode = env::var_os("POSIXLY_CORRECT").is_some();

    while let Some(argument) = args.next() {
        let bytes = argument.as_bytes();
        if bytes == b"--" {
            target = target.or_else(|| args.next());
            break;
        }
        if !bytes.starts_with(b"-") || bytes == b"-" {
            target.get_or_insert(argument);
            if posix_mode {
                break;
            }
            continue;
        }

        let mut long = None;
        let mut flags = if let Some(long_arg) = bytes.strip_prefix(b"--") {
            let mut parts = long_arg.splitn(2, |&byte| byte == b'=');
            let name = parts.next().unwrap_or_default();
            let Some((_, flag)) = LONG_OPTIONS
                .iter()
                .find(|(option, _)| !name.is_empty() && option.starts_with(name))
            else {
                return Err(ParseError::Usage(format!(
                    "unrecognized option `{}'",
                    argument.to_string_lossy()
                )));
            };
            long = Some((OsStr::from_bytes(name), parts.next()));
            std::slice::from_ref(flag)
        } else {
            &bytes[1..]
        };

        while let Some((&flag, rest)) = flags.split_first() {
            let power = unit_power(flag);
            if power.is_some() || flag == b'n' {
                let attached = match long {
                    Some((_, value)) => value,
                    None if !rest.is_empty() => Some(rest),
                    None => None,
                };
                let value = attached
                    .map(|bytes| OsStr::from_bytes(bytes).to_os_string())
                    .or_else(|| args.next())
                    .ok_or_else(|| missing_value(flag, long.map(|(name, _)| name)))?;
                if let Some(power) = power {
                    options.set_minimum(flag, power, &value)?;
                } else {
                    options.max_lines = Some(
                        value
                            .to_str()
                            .and_then(|text| text.parse().ok())
                            .ok_or_else(|| {
                                ParseError::Usage(format!(
                                    "invalid value for --max-lines: '{}'",
                                    value.to_string_lossy()
                                ))
                            })?,
                    );
                }
                break;
            }
            if let Some((name, Some(_))) = long {
                return Err(ParseError::Usage(format!(
                    "option `--{}' doesn't allow an argument",
                    name.to_string_lossy()
                )));
            }

            match flag {
                b'h' => return Ok(Command::Help),
                b'v' => return Ok(Command::Version),
                b'u' => options.units = true,
                b'r' => options.reverse = true,
                b'f' => options.set_filter(EntryFilter::Files)?,
                b'd' => options.set_filter(EntryFilter::Directories)?,
                _ => {
                    let description = if posix_mode { "illegal" } else { "invalid" };
                    return Err(ParseError::Usage(format!(
                        "{description} option -- {}",
                        char::from(flag)
                    )));
                }
            }
            flags = rest;
        }
    }

    Ok(Command::List {
        target: target.map_or_else(|| PathBuf::from("."), PathBuf::from),
        options,
    })
}

impl Options {
    fn set_filter(&mut self, filter: EntryFilter) -> Result<(), ParseError> {
        if self.filter != EntryFilter::All && self.filter != filter {
            return Err(ParseError::Filter(
                "Cannot combine -f and -d options.".into(),
            ));
        }
        self.filter = filter;
        Ok(())
    }

    fn set_minimum(&mut self, flag: u8, power: i32, value: &OsStr) -> Result<(), ParseError> {
        if self.minimum_size.is_some() {
            return Err(ParseError::Filter(
                "Only one of -B, -K, -M, -G, or -T options can be specified.".into(),
            ));
        }
        self.minimum_size = Some(parse_minimum(value, power).ok_or_else(|| {
            ParseError::Filter(format!(
                "Invalid value for -{} option: '{}'",
                char::from(flag),
                value.to_string_lossy()
            ))
        })?);
        Ok(())
    }
}

fn unit_power(flag: u8) -> Option<i32> {
    Some(match flag {
        b'B' => 0,
        b'K' => 1,
        b'M' => 2,
        b'G' => 3,
        b'T' => 4,
        _ => return None,
    })
}

fn missing_value(flag: u8, name: Option<&OsStr>) -> ParseError {
    ParseError::Usage(match name {
        Some(name) => format!("option `--{}' requires an argument", name.to_string_lossy()),
        None => format!("option requires an argument -- {}", char::from(flag)),
    })
}

fn parse_minimum(argument: &OsStr, power: i32) -> Option<u64> {
    let text = argument.to_str()?;
    let value = text.trim_start_matches([' ', '\t', '\n', '\r', '\u{b}', '\u{c}']);
    if power == 0 {
        return u64::try_from(value.parse::<i64>().ok()?).ok();
    }
    if text.is_empty() {
        return Some(0);
    }

    let bytes = value.parse::<f64>().ok()? * 1024_f64.powi(power);
    (0.0..i64::MAX as f64)
        .contains(&bytes)
        .then_some(bytes as u64)
}
