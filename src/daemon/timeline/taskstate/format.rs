use std::path::Path;

use anyhow::{Context, Result, ensure};

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Field {
    pub offset: u32,
    pub size: u32,
    pub signed: u32,
}
unsafe impl aya::Pod for Field {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Settings {
    pub enabled: u32,
    pub pad: u32,
    pub thresholds: [u64; 3],
    pub sleep_mask: u64,
    pub disk_mask: u64,
    pub preempt_mask: u64,
    pub fields: [Field; 7],
    pub pad_end: u32,
}
unsafe impl aya::Pod for Settings {}

fn field(text: &str, name: &str, signed: bool) -> Result<Field> {
    let mut found = None;
    for line in text
        .lines()
        .filter(|line| line.trim_start().starts_with("field:"))
    {
        let columns: Vec<_> = line.split(';').collect();
        let declaration = columns[0]
            .strip_prefix("field:")
            .unwrap_or(columns[0])
            .trim();
        if declaration.split_whitespace().last() != Some(name) {
            continue;
        }
        ensure!(found.is_none(), "duplicate event field {name}");
        let number = |prefix: &str| -> Result<u32> {
            columns
                .iter()
                .find_map(|column| column.trim().strip_prefix(prefix))
                .with_context(|| format!("missing {prefix} for {name}"))?
                .trim()
                .parse()
                .context("invalid event field number")
        };
        let value = Field {
            offset: number("offset:")?,
            size: number("size:")?,
            signed: number("signed:")?,
        };
        ensure!(
            matches!(value.size, 1 | 2 | 4 | 8)
                && value
                    .offset
                    .checked_add(value.size)
                    .is_some_and(|end| end <= 256),
            "unsupported event field bounds: {name}"
        );
        ensure!(
            value.signed <= 1 && (value.signed != 0) == signed,
            "unsupported event field signedness: {name}"
        );
        found = Some(value);
    }
    found.with_context(|| format!("missing event field {name}"))
}

fn constant(text: &str) -> Result<u64> {
    fn expression(input: &mut &str, minimum: u8, depth: u8) -> Result<u64> {
        ensure!(depth < 32, "state expression nesting exceeds limit");
        *input = input.trim_start();
        let mut value = if let Some(rest) = input.strip_prefix('(') {
            *input = rest;
            let value = expression(input, 0, depth + 1)?;
            *input = input
                .trim_start()
                .strip_prefix(')')
                .context("unbalanced state expression")?;
            value
        } else {
            let length = input
                .bytes()
                .take_while(|byte| byte.is_ascii_hexdigit() || *byte == b'x')
                .count();
            ensure!(length > 0, "unsupported symbolic state expression");
            let number = &input[..length];
            *input = &input[length..];
            if let Some(hex) = number.strip_prefix("0x") {
                u64::from_str_radix(hex, 16)?
            } else {
                number.parse()?
            }
        };
        loop {
            *input = input.trim_start();
            let (operator, precedence) = if input.starts_with('|') {
                ("|", 1)
            } else if input.starts_with("<<") {
                ("<<", 2)
            } else if input.starts_with('+') {
                ("+", 3)
            } else {
                break;
            };
            if precedence < minimum {
                break;
            }
            *input = &input[operator.len()..];
            let right = expression(input, precedence + 1, depth + 1)?;
            value = match operator {
                "|" => value | right,
                "+" => value
                    .checked_add(right)
                    .context("state constant overflow")?,
                _ => value
                    .checked_shl(u32::try_from(right)?)
                    .context("state shift overflow")?,
            };
        }
        Ok(value)
    }
    ensure!(
        text.len() <= 1024 && text.is_ascii(),
        "state expression exceeds bounds"
    );
    let mut input = text;
    let value = expression(&mut input, 0, 0)?;
    ensure!(
        input.trim().is_empty(),
        "unsupported trailing state expression"
    );
    Ok(value)
}

fn state_masks(text: &str) -> Result<(u64, u64, u64)> {
    let print = text
        .lines()
        .find(|line| line.trim_start().starts_with("print fmt:"))
        .context("missing sched_switch print format")?;
    let mask = |label: &str| -> Result<u64> {
        let token = format!("\"{label}\"");
        let mut values = Vec::new();
        for (position, _) in print.match_indices(&token) {
            let Some(start) = print[..position].rfind('{') else {
                continue;
            };
            let Some((value, tail)) = print[start + 1..position].split_once(',') else {
                continue;
            };
            if !tail.trim().is_empty() {
                continue;
            }
            let value = value.trim();
            let parsed = if let Some(value) = value.strip_prefix("0x") {
                u64::from_str_radix(value, 16)
            } else {
                value.parse()
            };
            if let Ok(value) = parsed {
                values.push(value);
            }
        }
        ensure!(
            values.len() == 1 && values[0].is_power_of_two(),
            "unsupported numeric sched state {label}"
        );
        Ok(values[0])
    };
    let sleep = mask("S")?;
    let disk = mask("D")?;
    ensure!(sleep != disk, "overlapping S/D state encoding");
    let mut preempt = 0;
    if let Some(plus) = print.find("\"+\"") {
        let prefix = &print[..plus];
        let expression = prefix
            .rsplit("REC->prev_state")
            .next()
            .context("missing preemption expression")?
            .trim();
        let literal = expression
            .strip_prefix('&')
            .and_then(|s| s.split_once('?').map(|pair| pair.0))
            .context("unsupported preemption encoding")?;
        preempt = constant(literal)?;
        ensure!(
            preempt.is_power_of_two() && preempt & (sleep | disk) == 0,
            "unsupported preemption mask"
        );
    }
    Ok((sleep, disk, preempt))
}

pub(super) fn parse(
    switch: &str,
    wake: &str,
    new: &str,
    fork: &str,
    exit: &str,
) -> Result<Settings> {
    let (sleep_mask, disk_mask, preempt_mask) = state_masks(switch)?;
    let wake_pid = field(wake, "pid", true)?;
    ensure!(
        wake_pid == field(new, "pid", true)?,
        "sched_wakeup and sched_wakeup_new layouts differ"
    );
    Ok(Settings {
        sleep_mask,
        disk_mask,
        preempt_mask,
        fields: [
            field(switch, "prev_pid", true)?,
            field(switch, "next_pid", true)?,
            field(switch, "prev_state", true)?,
            wake_pid,
            field(fork, "parent_pid", true)?,
            field(fork, "child_pid", true)?,
            field(exit, "pid", true)?,
        ],
        ..Settings::default()
    })
}

pub(super) fn load() -> Result<Settings> {
    let base = [
        "/sys/kernel/tracing/events/sched",
        "/sys/kernel/debug/tracing/events/sched",
    ]
    .into_iter()
    .map(Path::new)
    .find(|path| path.join("sched_switch/format").is_file())
    .context("sched tracefs formats unavailable; mount tracefs and check permissions")?;
    let read = |name: &str| {
        std::fs::read_to_string(base.join(name).join("format"))
            .with_context(|| format!("cannot read {name} format"))
    };
    parse(
        &read("sched_switch")?,
        &read("sched_wakeup")?,
        &read("sched_wakeup_new")?,
        &read("sched_process_fork")?,
        &read("sched_process_exit")?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn switch() -> String {
        "field:pid_t prev_pid; offset:24; size:4; signed:1;\nfield:pid_t next_pid; offset:56; size:4; signed:1;\nfield:long prev_state; offset:32; size:8; signed:1;\nprint fmt: __print_flags(REC->prev_state, \"|\", { 1, \"S\" }, { 2, \"D\" }), REC->prev_state & 0x100 ? \"+\" : \"\"".into()
    }
    #[test]
    fn numeric_states_and_bounded_fields() {
        assert_eq!(state_masks(&switch()).unwrap(), (1, 2, 256));
        assert_eq!(field(&switch(), "prev_state", true).unwrap().size, 8);
        assert_eq!(std::mem::size_of::<Settings>(), 144);
        assert!(
            field(
                &switch().replace("offset:32", "offset:253"),
                "prev_state",
                true
            )
            .is_err()
        );
        assert!(
            field(
                &switch().replace("signed:1", "signed:0"),
                "prev_state",
                true
            )
            .is_err()
        );
    }
    #[test]
    fn refuses_symbolic_and_duplicate_encoding() {
        assert_eq!(
            constant("(((0x0 | 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40) + 1) << 1)").unwrap(),
            256
        );
        assert!(constant("1 << 64").is_err());
        assert!(constant("TASK_REPORT_MAX").is_err());
        assert!(state_masks(&switch().replace("{ 1,", "{ TASK_INTERRUPTIBLE,")).is_err());
        assert!(state_masks(&switch().replace("{ 2,", "{ 1,")).is_err());
        assert!(
            field(
                &(switch() + "\nfield:long prev_state; offset:32; size:8; signed:1;"),
                "prev_state",
                true
            )
            .is_err()
        );
    }
}
