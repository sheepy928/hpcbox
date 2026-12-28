//! Sizes from the #SBATCH lines of a guest's script. They only fill in what its
//! request left out. The broker receives plain numbers and checks them against
//! the policy as usual. Neither it nor Slurm ever acts on a directive.
use super::{Resources, Sizes};
use anyhow::{bail, Result};

#[derive(Default)]
struct Header {
    tasks: Option<u32>,
    tasks_per_node: Option<u32>,
    cpus_per_task: Option<u32>,
    mem_mb_per_node: Option<u32>,
    minutes: Option<u32>,
    gpus: Option<u32>,
    gpus_per_node: Option<u32>,
}

impl Sizes {
    /// An explicit size wins over the script's, and that one over the default. Also
    /// returns the options that have no effect, so that the guest can be told.
    pub fn resolve(&self, script: &str) -> Result<(Resources, Vec<String>)> {
        let nodes = self.nodes.unwrap_or(1);
        let mut h = Header::default();
        let mut ignored = vec![];
        for (option, value) in options(script) {
            let shown = match &value {
                Some(v) if option.starts_with("--") => format!("{option}={v}"),
                Some(v) => format!("{option} {v}"),
                None => option.clone(),
            };
            let v = value.as_deref().unwrap_or_default();
            let mut typed = false;
            let used = match option.as_str() {
                o if o == "-a" || abbreviates(o, "--array", "--ar") => bail!("this script asks for {shown}. hpcbox starts one job per submission. Remove that line and submit once per task"),
                o if o == "-d" || abbreviates(o, "--dependency", "--dep") => bail!("this script asks for {shown}. hpcbox does not order jobs. Remove that line and submit after the earlier ticket has finished"),
                "--ntasks" | "-n" => set(&mut h.tasks, count(v)),
                "--ntasks-per-node" | "--tasks-per-node" => set(&mut h.tasks_per_node, count(v)),
                "--cpus-per-task" | "-c" => set(&mut h.cpus_per_task, count(v)),
                "--mem" => set(&mut h.mem_mb_per_node, mebibytes(v)),
                "--time" | "-t" => set(&mut h.minutes, minutes(v)),
                "--gpus" | "-G" => set(&mut h.gpus, gpus(v, &mut typed)),
                "--gpus-per-node" => set(&mut h.gpus_per_node, gpus(v, &mut typed)),
                "--gres" => {
                    let n = match v.strip_prefix("gpu") {
                        Some("") => Some(1),
                        Some(spec) => spec.strip_prefix(':').and_then(|n| gpus(n, &mut typed)),
                        None => None,
                    };
                    set(&mut h.gpus_per_node, n)
                }
                "--nodes" | "-N" => count(v) == Some(nodes),
                _ => false,
            };
            if !used {
                ignored.push(shown);
            } else if typed {
                ignored.push(format!("the GPU type in {shown}"));
            }
        }
        let tasks = h
            .tasks
            .or(h.tasks_per_node.map(|n| n.saturating_mul(nodes)));
        let cpus = (tasks.is_some() || h.cpus_per_task.is_some()).then(|| {
            tasks
                .unwrap_or(nodes)
                .saturating_mul(h.cpus_per_task.unwrap_or(1))
        });
        let per_node = |n: Option<u32>| n.map(|n| n.saturating_mul(nodes));
        let resources = Resources {
            nodes,
            cpus: self.cpus.or(cpus).unwrap_or(1),
            mem_mb: self.mem_mb.or(per_node(h.mem_mb_per_node)).unwrap_or(0),
            minutes: self.minutes.or(h.minutes).unwrap_or(10),
            gpus: self
                .gpus
                .or(h.gpus)
                .or(per_node(h.gpus_per_node))
                .unwrap_or(0),
        };
        Ok((resources, ignored))
    }
}

/// sbatch accepts a long option from its shortest unique beginning on.
fn abbreviates(option: &str, name: &str, shortest: &str) -> bool {
    option.starts_with(shortest) && name.starts_with(option)
}

/// Keep a value that could be read. Otherwise the option has no effect.
fn set(field: &mut Option<u32>, value: Option<u32>) -> bool {
    *field = value.or(*field);
    value.is_some()
}

/// The options sbatch would read, up to the first command of the script.
fn options(script: &str) -> Vec<(String, Option<String>)> {
    let mut found = vec![];
    for line in script.lines() {
        let Some(rest) = line.strip_prefix("#SBATCH") else {
            if line.trim_start().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            break;
        };
        let mut words = words(rest).into_iter().peekable();
        while let Some(word) = words.next() {
            // --name=value, --name value, -x value or -xvalue
            let (option, value) = match word.split_once('=') {
                Some((name, value)) if word.starts_with("--") => (name.into(), Some(value.into())),
                _ if word.starts_with("--") || word.chars().count() <= 2 => (word, None),
                _ if word.starts_with('-') => {
                    let end = word.char_indices().nth(2).map_or(word.len(), |(i, _)| i);
                    (word[..end].to_owned(), Some(word[end..].to_owned()))
                }
                _ => (word, None),
            };
            let value = value.or_else(|| words.next_if(|next| !next.starts_with('-')));
            found.push((option, value));
        }
    }
    found
}

/// Split a line as sbatch does. Quotes group words. A # outside them starts a
/// comment, even within a word. A backslash makes the next character literal.
fn words(line: &str) -> Vec<String> {
    let mut words = vec![];
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match quote {
            _ if c == '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            None if c.is_whitespace() => words.extend(word.take()),
            None if c == '#' => break,
            _ => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

fn count(text: &str) -> Option<u32> {
    text.parse().ok().filter(|n| *n > 0)
}

/// "2", "a100:2", "a100=2" or "a100". The type selects nodes, which is up to the policy.
fn gpus(text: &str, typed: &mut bool) -> Option<u32> {
    let (kind, n) = match text.rsplit_once([':', '=']) {
        Some((kind, n)) => (kind, count(n)?),
        None if text.starts_with(|c: char| c.is_ascii_alphabetic()) => (text, 1),
        None => ("", count(text)?),
    };
    *typed = !kind.is_empty();
    (!kind.contains(',')).then_some(n)
}

/// Slurm's memory sizes in MiB, rounded up. A plain number is in MiB.
fn mebibytes(text: &str) -> Option<u32> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let n = u64::from(count(digits)?);
    let mib = match text[digits.len()..].to_ascii_uppercase().as_str() {
        "K" | "KB" => n.div_ceil(1024),
        "" | "M" | "MB" => n,
        "G" | "GB" => n * 1024,
        "T" | "TB" => n * 1024 * 1024,
        _ => return None,
    };
    mib.try_into().ok()
}

/// Slurm's time formats in minutes, rounded up.
fn minutes(text: &str) -> Option<u32> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (Some(days.parse::<u32>().ok()?), clock),
        None => (None, text),
    };
    let parts = clock
        .split(':')
        .map(|part| part.parse::<u32>().ok().map(u64::from))
        .collect::<Option<Vec<_>>>()?;
    let seconds = match (days, parts.as_slice()) {
        (_, [h, m, s]) => h * 3600 + m * 60 + s,
        (Some(_), [h, m]) => h * 3600 + m * 60,
        (Some(_), [h]) => h * 3600,
        (None, [m, s]) => m * 60 + s,
        (None, [m]) => m * 60,
        _ => return None,
    };
    let total = u64::from(days.unwrap_or(0)) * 86400 + seconds;
    total.div_ceil(60).try_into().ok().filter(|m| *m > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sizes(script: &str) -> ([u32; 5], Vec<String>) {
        resolve(&Sizes::default(), script)
    }

    fn resolve(sizes: &Sizes, script: &str) -> ([u32; 5], Vec<String>) {
        let (r, ignored) = sizes.resolve(script).unwrap();
        ([r.nodes, r.cpus, r.mem_mb, r.minutes, r.gpus], ignored)
    }

    #[test]
    fn a_script_supplies_the_sizes_a_request_leaves_out() {
        let script = "#!/bin/bash\n# comment\n\n#SBATCH --job-name=train --nodes=1\n\
            #SBATCH --output=logs/%j.out   # where?\n#SBATCH --cpus-per-task=16\n\
            #SBATCH --mem=64G\n#SBATCH --time=08:00:00\n#SBATCH --gres=gpu:a100:1\n\
            #SBATCH --constraint=\"a100_80|a100 sxm\"\nset -e\n#SBATCH --mem=1G\n";
        let ignored = [
            "--job-name=train",
            "--output=logs/%j.out",
            "the GPU type in --gres=gpu:a100:1",
            "--constraint=a100_80|a100 sxm",
        ];
        let (all, rest) = sizes(script);
        assert_eq!(all, [1, 16, 65536, 480, 1]);
        assert_eq!(rest, ignored);
        let own = Sizes {
            cpus: Some(4),
            gpus: Some(0),
            ..Default::default()
        };
        assert_eq!(resolve(&own, script).0, [1, 4, 65536, 480, 0]);
        // No script, or one without directives, keeps the defaults.
        for plain in ["", "echo ok\n#SBATCH --mem=64G\n"] {
            assert_eq!(sizes(plain), ([1, 1, 0, 10, 0], vec![]));
        }
    }

    #[test]
    fn slurm_counts_become_job_totals() {
        let script = "#SBATCH -N 2 --ntasks-per-node=2 -c8 --mem 1000 --gpus-per-node=4 -t 90\n";
        let two = Sizes {
            nodes: Some(2),
            ..Default::default()
        };
        assert_eq!(resolve(&two, script), ([2, 32, 2000, 90, 8], vec![]));
        // Without --nodes the request is for one node, whatever the script says.
        let (one, ignored) = sizes(script);
        assert_eq!(one, [1, 16, 1000, 90, 4]);
        assert_eq!(ignored, ["-N 2"]);
        assert_eq!(sizes("#SBATCH -n 6 -G a100:2").0, [1, 6, 0, 10, 2]);
        let (typed, ignored) = sizes("#SBATCH --gres=gpu:a100=2 --tasks-per-node=3#3 -c 9");
        assert_eq!(typed, [1, 3, 0, 10, 2]);
        assert_eq!(ignored, ["the GPU type in --gres=gpu:a100=2"]);
        let (escaped, ignored) = sizes(r#"#SBATCH -J a\#1 -c 2 -o "b\"c"\ d --mem=5 # -n 3"#);
        assert_eq!(escaped, [1, 2, 5, 10, 0]);
        assert_eq!(ignored, ["-J a#1", "-o b\"c d"]);
        // A total wins over a count per node, in either order.
        for totals in ["--gpus=3 --ntasks=5", ""] {
            let per_node = "--gres=gpu:1 --ntasks-per-node=2";
            let script = format!("#SBATCH {per_node} {totals}\n#SBATCH {totals} {per_node}");
            let expected = if totals.is_empty() { (2, 1) } else { (5, 3) };
            let (all, _) = sizes(&script);
            assert_eq!((all[1], all[4]), expected);
        }
    }

    #[test]
    fn unreadable_sizes_are_reported_not_guessed() {
        for option in [
            "--mem=0",
            "--mem=lots",
            "--time=UNLIMITED",
            "--time=0",
            "--time=1:2:3:4",
            "--cpus-per-task=-1",
            "--gres=shard:2",
            "--gres=gpu:a100:1,gpu:l40s:1",
            "--exclusive",
        ] {
            let (all, ignored) = sizes(&format!("#SBATCH {option}\n"));
            assert_eq!(all, [1, 1, 0, 10, 0], "{option}");
            assert_eq!(ignored, [option]);
        }
        for (text, expected) in [
            ("90", 90),
            ("90:30", 91),
            ("1:30:00", 90),
            ("2-0", 2880),
            ("1-12:30", 2190),
            ("3-00:00:00", 4320),
        ] {
            assert_eq!(minutes(text), Some(expected), "{text}");
        }
        for (text, expected) in [("500", 500), ("1025K", 2), ("2GB", 2048), ("1T", 1 << 20)] {
            assert_eq!(mebibytes(text), Some(expected), "{text}");
        }
        for huge in ["4294967295T", "4294967295-0"] {
            assert_eq!(mebibytes(huge), None);
            assert_eq!(minutes(huge), None);
        }
    }

    #[test]
    fn options_that_change_what_runs_are_refused() {
        for option in [
            "--array=0-3",
            "--arr=0-3",
            "-a 1",
            "--dependency=afterok:7",
            "--dep=singleton",
            "-d singleton",
        ] {
            let script = format!("#SBATCH --mem=1G\n#SBATCH {option}\ntrue\n");
            let error = Sizes::default().resolve(&script).unwrap_err().to_string();
            assert!(error.contains(&format!("asks for {option}.")), "{error}");
        }
    }
}
