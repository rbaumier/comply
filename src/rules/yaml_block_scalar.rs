//! Block scalars, as a YAML loader reads them.

/// Header and body of block scalar `raw`.
/// A comment ends the header; the body starts below it.
#[must_use]
pub fn block_parts(raw: &str) -> (&str, &str) {
    let (header, body) = raw.split_once('\n').unwrap_or((raw, ""));
    let header = header.split('#').next().unwrap_or_default().trim_end();
    (header, body)
}

/// Text of block scalar `raw`, once loaded.
/// `holder` indents the node holding it.
/// `None` on a rejected header.
/// `+` keeps one break: the node ends at its text.
#[must_use]
pub fn block_text(raw: &str, holder: usize) -> Option<String> {
    let (header, body) = block_parts(raw);
    let mut indicators = header.chars();
    let style = indicators.next()?;
    let (mut chomp, mut width) = (None, None);
    for indicator in indicators {
        match indicator {
            '-' | '+' if chomp.is_none() => chomp = Some(indicator),
            '1'..='9' if width.is_none() => {
                width = indicator
                    .to_digit(10)
                    .and_then(|digit| usize::try_from(digit).ok())
            }
            _ => return None,
        }
    }
    let lines: Vec<&str> = body.lines().collect();
    let first = lines.iter().find(|line| !line.trim().is_empty());
    let found = first.map_or(0, |line| {
        line.len()
            .saturating_sub(line.trim_start_matches(' ').len())
    });
    let indent = width.map_or(found, |width| holder.saturating_add(width));
    let content: Vec<&str> = lines
        .iter()
        .map(|line| line.get(indent..).unwrap_or_default())
        .collect();
    let end = content
        .iter()
        .rposition(|line| !line.is_empty())
        .map_or(0, |at| at.saturating_add(1));
    let kept = content.get(..end).unwrap_or_default();
    let text = match style {
        '|' => kept.join("\n"),
        '>' => fold_block(kept),
        _ => return None,
    };
    let breaks = match chomp {
        Some('-') => 0,
        Some(_) => 1,
        None => usize::from(end > 0),
    };
    Some(text + &"\n".repeat(breaks))
}

/// Joins the lines of a folded block scalar.
/// A break between two text lines reads as a space.
/// A more indented line keeps its breaks.
fn fold_block(lines: &[&str]) -> String {
    let is_spaced = |line: &str| line.starts_with([' ', '\t']);
    let mut folded = String::new();
    let mut previous: Option<&str> = None;
    let mut empty_lines = 0_usize;
    for &line in lines {
        if line.is_empty() {
            empty_lines = empty_lines.saturating_add(1);
            continue;
        }
        let joint = match previous {
            Some(before) if is_spaced(before) || is_spaced(line) => {
                "\n".repeat(empty_lines.saturating_add(1))
            }
            Some(_) if empty_lines == 0 => " ".to_owned(),
            Some(_) | None => "\n".repeat(empty_lines),
        };
        folded.push_str(&joint);
        folded.push_str(line);
        previous = Some(line);
        empty_lines = 0;
    }
    folded
}
