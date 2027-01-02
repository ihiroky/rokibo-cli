//! Arguments from the standard input, for any command that takes a list of settings.

use std::io::Read;
use std::str::FromStr;

use crate::error::{Error, Result};

/// Replaces `-` with the lines of `input`, one argument each, without any quoting.
/// A setting in `single`, or any setting without a list, takes one value, so the line gives way to
/// an argument that sets it too.
/// Does not touch `input` without a `-`, as a script may have left it open.
pub fn expand(args: &mut Vec<String>, single: Option<&[&str]>, mut input: impl Read) -> Result<()> {
    let Some(at) = args.iter().position(|arg| arg == "-") else {
        return Ok(());
    };
    if args[at + 1..].iter().any(|arg| arg == "-") {
        return Err(Error::usage("- は1回だけ指定できます。"));
    }
    let mut text = String::new();
    input
        .read_to_string(&mut text)
        .map_err(|error| Error::failed(format!("標準入力を読み取れませんでした: {error}")))?;
    let mut lines: Vec<_> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect();
    // The command on the other side of a pipe probably failed.
    if lines.is_empty() {
        return Err(Error::usage("標準入力に設定がありません。"));
    }
    let key = |text: &String| text.split_once('=').map(|(name, _)| name.to_owned());
    let single: Vec<_> = match single {
        Some(single) => single.iter().map(|key| (*key).to_owned()).collect(),
        None => args.iter().filter_map(key).collect(),
    };
    for single in single {
        let sets = |text: &String| key(text).as_ref() == Some(&single);
        // Leave repeated lines for the command to refuse.
        if args.iter().any(sets) && lines.iter().filter(|line| sets(line)).count() == 1 {
            lines.retain(|line| !sets(line));
        }
    }
    args.splice(at..=at, lines);
    Ok(())
}

/// Refuses a wrong argument while clap can still point at it. `-` is replaced only later.
pub fn check<T: FromStr<Err = String>>(text: &str) -> std::result::Result<String, String> {
    if text != "-" {
        text.parse::<T>()?;
    }
    Ok(text.to_owned())
}

/// Parses the arguments after `expand`.
pub fn parse<T: FromStr<Err = String>>(settings: &[String]) -> Result<Vec<T>> {
    let parse = |text: &String| {
        text.parse()
            .map_err(|reason| Error::usage(format!("{text}: {reason}")))
    };
    settings.iter().map(parse).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Kind;

    fn expanded(args: &[&str], input: &[u8]) -> std::result::Result<Vec<String>, Kind> {
        let mut args = args.iter().map(|arg| (*arg).to_owned()).collect();
        expand(&mut args, Some(&["name"]), input).map_err(|error| error.kind)?;
        Ok(args)
    }

    #[test]
    fn replaces_the_dash_with_lines() {
        assert_eq!(
            expanded(&["a=1", "-", "b=2"], b"x= \"1\" \r\n\n \n-\ny=2").unwrap(),
            ["a=1", "x= \"1\" ", "-", "y=2", "b=2"]
        );
        assert_eq!(expanded(&["-", "-"], b"x=1"), Err(Kind::Usage));
        assert_eq!(expanded(&["a=1", "-"], b"\n"), Err(Kind::Usage));
        assert_eq!(expanded(&["-"], b"\xff"), Err(Kind::Failed));
    }

    #[test]
    fn prefers_the_arguments_for_single_values() {
        let input = b"name=a\nstep=1\nnames=x";
        for (args, wanted) in [
            (["name=b", "-"], ["name=b", "step=1", "names=x"]),
            (["-", "name=b"], ["step=1", "names=x", "name=b"]),
        ] {
            assert_eq!(expanded(&args, input).unwrap(), wanted);
        }
        assert_eq!(
            expanded(&["step=0", "-", "step=2"], b"step=1").unwrap(),
            ["step=0", "step=1", "step=2"]
        );
        assert_eq!(expanded(&["name=b", "-"], b"name=a").unwrap(), ["name=b"]);
        let mut all = vec!["-".to_owned(), "1=c".to_owned()];
        expand(&mut all, None, &b"0=a\n1=b"[..]).unwrap();
        assert_eq!(all, ["0=a", "1=c"]);
        // The command refuses these.
        let repeated = expanded(&["name=b", "-"], b"name=a\nname=c").unwrap();
        assert_eq!(repeated.len(), 3);
    }

    #[test]
    fn leaves_the_input_alone_without_a_dash() {
        struct Untouchable;
        impl Read for Untouchable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("read the input")
            }
        }
        let mut args = vec!["a=-".to_owned()];
        expand(&mut args, None, Untouchable).unwrap();
        assert_eq!(args, ["a=-"]);
    }
}
