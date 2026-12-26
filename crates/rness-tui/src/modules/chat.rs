//! Chat module: renders the conversation (durable entries + live stream)
//! into the message_body slot, tool results as inline cards.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use rness_protocol::events::{ContentPart, UserIntent};

use crate::app::Entry;
use crate::component::{Component, Ctx};
use crate::core::render::render_markdown;
use crate::core::viewport::render_bottom_anchored;
use crate::modules::tool_cards::CardCache;
use crate::slots::{Slots, MESSAGE_BODY};

#[derive(Default)]
pub struct Chat {
    /// Lua-rendered cards, host-published. Hit = plugin card; miss =
    /// built-in card. Default cache is empty forever when no Lua host
    /// feeds it — zero magic, zero cost.
    selected_message: Option<String>,
    message_expanded: bool,
    message_scroll: usize,
    cards: CardCache,
    config: serde_json::Value,
    focused_call: Option<String>,
    expanded: std::collections::HashMap<String, bool>,
    session: Option<String>,
    thinking_expanded: std::collections::HashMap<(usize, usize), bool>,
    card_rows: std::collections::HashMap<String, usize>,
    total_rows: usize,
    viewport_height: usize,
    focused_thinking: Option<(usize, usize)>,
    last_area: Rect,
    entry_cache: Vec<(u64, String, Vec<Line<'static>>)>,
    evicted: std::collections::HashSet<usize>,
    /// Evicted entries whose `row_ends` height is an estimate, not a
    /// layout. Refilled when visible, otherwise a batch per frame.
    stale: std::collections::BTreeSet<usize>,
    /// Stale entries offered to the next idle frame: the number that fit
    /// `REFILL_BUDGET` at the last measured rate (an upper bound; the
    /// budget is enforced per entry).
    refill_batch: usize,
    refill: Vec<usize>,
    resident_bytes: std::collections::HashMap<usize, usize>,
    retained_bytes: usize,
    cached_ids: Vec<String>,
    cached_positions: std::collections::HashMap<String, usize>,
    scroll_anchor: Option<(String, usize)>,
    live_scroll_anchor: Option<(Option<usize>, usize)>,
    last_scroll: usize,
    durable_stamp: Option<String>,
    cache_epoch: u64,
    cache_view: String,
    cache_card_revision: u64,
    cache_history_revision: u64,
    cache_interaction: String,
    cached_calls: std::collections::HashMap<String, usize>,
    cached_assistants: std::collections::HashMap<usize, usize>,
    cache_focused_call: Option<String>,
    cache_expanded: std::collections::HashMap<String, bool>,
    cache_focused_thinking: Option<(usize, usize)>,
    cache_thinking_expanded: std::collections::HashMap<(usize, usize), bool>,
    cache_args: std::collections::HashMap<String, serde_json::Value>,
    #[cfg(test)]
    entry_visits: usize,
    /// Passes over `row_ends` shifting refilled heights (one per frame).
    #[cfg(test)]
    row_shift_passes: usize,
    /// Replaces `REFILL_BUDGET` so tests can force budget skips.
    #[cfg(test)]
    refill_budget: Option<std::time::Duration>,
    row_ends: Vec<usize>,
    cache_theme: Option<crate::theme::Theme>,
    cache_width: u16,
    cache_config: serde_json::Value,
    /// Temporarily reveal user-role entries whose resolved options say
    /// `visible = false` (hidden hook/job/instruction messages).
    show_hidden: bool,
    cache_show_hidden: bool,
    /// Lay out every entry on a full rebuild instead of only the tail
    /// window. Layout probes need exact heights for scroll targets.
    exact_layout: bool,
}

/// Previous layout (width, id → index, row ends) used to estimate the height
/// of entries a full rebuild leaves stale until they scroll into view.
type OldLayout = (u16, std::collections::HashMap<String, usize>, Vec<usize>);

/// Row estimate for an entry a lazy rebuild has not laid out. Rescales the
/// previous height when one exists; otherwise approximates from content.
/// Wrong estimates are corrected when the entry is refilled.
fn estimate_rows(entry: &Entry, id: &str, width: u16, old: Option<&OldLayout>) -> usize {
    if let Some((old_width, positions, ends)) = old {
        if let Some(&index) = positions.get(id) {
            if let Some(&end) = ends.get(index) {
                let height = end - index.checked_sub(1).map_or(0, |i| ends[i]);
                if height == 0 || *old_width == width {
                    return height;
                }
                let scaled = height * usize::from(*old_width) / usize::from(width.max(1));
                return scaled.max(1);
            }
        }
    }
    let width = usize::from(width.max(1));
    let text_rows = |text: &str| {
        text.lines()
            .map(|line| line.len() / width + 1)
            .sum::<usize>()
    };
    match entry {
        Entry::User { content, .. } | Entry::Assistant { content, .. } => {
            2 + content
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => text_rows(text),
                    ContentPart::Thinking { .. } => 4,
                    _ => 1,
                })
                .sum::<usize>()
        }
        Entry::Notice(text) => text_rows(text),
        _ => 3,
    }
}

/// Config key for an engine-injected message's provenance. A subagent
/// settle notice is a `JobCompletion` with a `settle:<child>:<turn>` id.
fn source_key(source: &rness_protocol::events::MessageSource) -> &'static str {
    use rness_protocol::events::MessageSource;
    match source {
        MessageSource::Hook { .. } => "hook",
        MessageSource::Instructions { .. } => "instructions",
        MessageSource::Context { .. } => "context",
        MessageSource::JobCompletion { id } if id.starts_with("settle:") => "agent",
        MessageSource::JobCompletion { .. } => "job",
        MessageSource::ExternalPrompt { .. } => "external",
        MessageSource::Channel { .. } => "channel",
    }
}

/// Layer per-source options over the resolved `user` options:
/// `user` → `user.sources.<kind>` → `user.sources.hook.tags.<tag>` /
/// `user.sources.context.names.<name>`. Subagent notices (`agent`) layer
/// over the `job` style, so a theme without `agent` still shows a job card.
fn source_options(
    base: &serde_json::Value,
    source: Option<&rness_protocol::events::MessageSource>,
) -> serde_json::Value {
    let Some(source) = source else {
        return base.clone();
    };
    let key = source_key(source);
    let mut options = base.clone();
    if key == "agent" {
        options = merge_options(&options, &base["sources"]["job"]);
    }
    let specific = &base["sources"][key];
    options = merge_options(&options, specific);
    match source {
        rness_protocol::events::MessageSource::Hook { tag: Some(tag), .. } => {
            options = merge_options(&options, &specific["tags"][tag.as_str()]);
        }
        rness_protocol::events::MessageSource::Context { name, .. } => {
            options = merge_options(&options, &specific["names"][name.as_str()]);
        }
        _ => {}
    }
    options
}

/// Mount the module (composition-root seam, same as future Lua installs).
/// Returns the card cache handle the host publishes Lua cards into.
pub fn install(slots: &mut Slots) -> CardCache {
    let cards = CardCache::default();
    slots.mount(
        MESSAGE_BODY,
        0,
        Box::new(Chat {
            cards: cards.clone(),
            config: serde_json::Value::Null,
            focused_call: None,
            expanded: Default::default(),
            session: None,
            thinking_expanded: Default::default(),
            card_rows: Default::default(),
            total_rows: 0,
            viewport_height: 0,
            focused_thinking: None,
            last_area: Rect::default(),
            ..Default::default()
        }),
    );
    cards
}

fn entry_fingerprint(entry: &Entry) -> u64 {
    use std::{fmt::Write, hash::Hasher};
    struct Digest(std::collections::hash_map::DefaultHasher);
    impl std::fmt::Write for Digest {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0.write(text.as_bytes());
            Ok(())
        }
    }
    let mut digest = Digest(Default::default());
    write!(&mut digest, "{entry:?}").expect("hash formatting");
    digest.0.finish()
}

fn row_bytes(rows: &Vec<Line<'_>>) -> usize {
    rows.capacity() * std::mem::size_of::<Line<'_>>()
        + rows
            .iter()
            .map(|row| {
                row.spans.capacity() * std::mem::size_of::<ratatui::text::Span<'_>>()
                    + row
                        .spans
                        .iter()
                        .map(|span| match &span.content {
                            std::borrow::Cow::Owned(text) => text.capacity(),
                            std::borrow::Cow::Borrowed(_) => 0,
                        })
                        .sum::<usize>()
            })
            .sum::<usize>()
}

const TOOL_CARD_MAX_LINES: usize = 6;

use crate::core::terminal_text::sanitize;

fn card_rows(
    row: crate::modules::tool_cards::CardLine,
    width: u16,
    theme: &crate::theme::Theme,
) -> Vec<Line<'static>> {
    card_rows_limited(row, width, theme, usize::MAX)
}

/// Bound code blocks by physical lines; diffs and ordinary rows retain their
/// full rendering behavior. The caller budgets one extra row for truncation.
fn card_rows_limited(
    row: crate::modules::tool_cards::CardLine,
    width: u16,
    theme: &crate::theme::Theme,
    max_lines: usize,
) -> Vec<Line<'static>> {
    let Some(block) = &row.block else {
        return vec![card_line(row, width, theme)];
    };
    let source_bytes = ["before", "after", "text"]
        .iter()
        .map(|key| block[*key].as_str().map_or(0, str::len))
        .fold(0usize, usize::saturating_add);
    if source_bytes > 256 * 1024 {
        return vec![Line::styled(
            "Block omitted: snapshot exceeds rendering limit",
            theme.dim,
        )];
    }
    let language = if block["syntax_highlight"] == false {
        ""
    } else {
        block["language"].as_str().unwrap_or("")
    };
    let code_limit = if block["kind"] == "code" {
        max_lines
    } else {
        usize::MAX
    };
    // Sanitize whole source lines before highlighting: tabs must use source
    // columns, not restart at each syntax span (or include the line-number gutter).
    // Keep the original block intact for diffing and copy/editor snapshots.
    let safe_source = |source: &str, limit: usize| {
        source
            .lines()
            .take(limit)
            .map(|line| format!("{}\n", sanitize(line)))
            .collect::<String>()
    };
    let before_colors = if block["kind"] == "code" {
        None
    } else {
        crate::core::highlight::highlight_code(
            &safe_source(block["before"].as_str().unwrap_or(""), usize::MAX),
            language,
        )
    };
    let after_colors = crate::core::highlight::highlight_code_limited(
        &safe_source(
            block["after"]
                .as_str()
                .or_else(|| block["text"].as_str())
                .unwrap_or(""),
            code_limit,
        ),
        language,
        code_limit,
    );
    let mut result = Vec::new();
    let mut push = |text: &str,
                    number: usize,
                    sign: &str,
                    style: ratatui::style::Style,
                    colored: Option<&Line<'static>>| {
        let highlighted = vec![colored
            .cloned()
            .unwrap_or_else(|| Line::raw(sanitize(text)))];
        for code in highlighted {
            let gutter = if block["line_numbers"] == false {
                sign.to_owned()
            } else {
                format!("{number:>4} {sign}")
            };
            let gutter_style = theme
                .resolve_style(&block["styles"]["gutter"], theme.dim)
                .unwrap_or(theme.dim);
            let mut spans = vec![Span::styled(gutter, gutter_style)];
            spans.extend(code.spans.into_iter().map(|span| {
                let mut combined = style.patch(span.style);
                combined.bg = style.bg;
                span.style(combined)
            }));
            let used = Line::from(spans.clone()).width();
            spans.push(Span::styled(
                " ".repeat(usize::from(width).saturating_sub(used)),
                style,
            ));
            result.push(Line::from(spans).style(style));
        }
    };
    if block["kind"] == "diff" {
        let before = block["before"].as_str().unwrap_or("");
        let after = block["after"].as_str().unwrap_or("");
        let old_start = block["old_start"].as_u64().unwrap_or(1) as usize;
        let new_start = block["new_start"].as_u64().unwrap_or(1) as usize;
        if before.len().saturating_add(after.len()) > 256 * 1024 {
            return vec![Line::styled(
                "Diff omitted: snapshot exceeds rendering limit",
                theme.dim,
            )];
        }
        let diff = similar::TextDiff::configure()
            .timeout(std::time::Duration::from_millis(20))
            .diff_lines(before, after);
        let context = block["context_lines"].as_u64().unwrap_or(3).min(1000) as usize;
        let mut added = 0;
        let mut removed = 0;
        for change in diff.iter_all_changes() {
            match change.tag() {
                similar::ChangeTag::Insert => added += 1,
                similar::ChangeTag::Delete => removed += 1,
                _ => {}
            }
        }
        for (group_index, group) in diff.grouped_ops(context).iter().enumerate() {
            if group_index > 0 {
                push("…", 0, "  ", theme.dim, None);
            }
            for op in group {
                for change in diff.iter_changes(op) {
                    let (name, sign, fallback, number) = match change.tag() {
                        similar::ChangeTag::Delete => (
                            "removed",
                            "- ",
                            theme.removed,
                            old_start + change.old_index().unwrap_or(0),
                        ),
                        similar::ChangeTag::Insert => (
                            "added",
                            "+ ",
                            theme.added,
                            new_start + change.new_index().unwrap_or(0),
                        ),
                        similar::ChangeTag::Equal => (
                            "context",
                            "  ",
                            theme.tool_output,
                            new_start + change.new_index().unwrap_or(0),
                        ),
                    };
                    let style = theme
                        .resolve_style(&block["styles"][name], fallback)
                        .unwrap_or(fallback);
                    let colored = if change.tag() == similar::ChangeTag::Delete {
                        before_colors
                            .as_ref()
                            .and_then(|lines| change.old_index().and_then(|i| lines.get(i)))
                    } else {
                        after_colors
                            .as_ref()
                            .and_then(|lines| change.new_index().and_then(|i| lines.get(i)))
                    };
                    push(
                        change.value().trim_end_matches('\n'),
                        number,
                        sign,
                        style,
                        colored,
                    );
                    if change.missing_newline() && block["fragment"] != true {
                        push(
                            "\\ No newline at end of file",
                            number,
                            "  ",
                            theme.dim,
                            None,
                        );
                    }
                }
            }
        }
        if block["summary"] == true {
            result.insert(
                0,
                Line::styled(
                    format!("Added {added} lines, removed {removed} lines"),
                    theme.dim,
                ),
            );
        }
    } else {
        let start = block["start_line"].as_u64().unwrap_or(1) as usize;
        for (index, text) in block["text"]
            .as_str()
            .unwrap_or("")
            .lines()
            .take(code_limit)
            .enumerate()
        {
            push(
                text,
                start + index,
                "",
                theme.code_block,
                after_colors.as_ref().and_then(|lines| lines.get(index)),
            );
        }
    }
    result
}

fn card_line(
    row: crate::modules::tool_cards::CardLine,
    width: u16,
    theme: &crate::theme::Theme,
) -> Line<'static> {
    let base = theme.card_style(&row.style);
    let decode = |span: rness_kernel::presentation::StyledSpan| {
        Span::styled(
            sanitize(&span.text),
            theme.resolve_style(&span.style, base).unwrap_or(base),
        )
    };
    let mut left = if row.spans.is_empty() {
        vec![Span::styled(sanitize(&row.text), base)]
    } else {
        row.spans.into_iter().map(decode).collect()
    };
    let right: Vec<_> = row.right.into_iter().map(decode).collect();
    if !right.is_empty() {
        let right = visual_rows(Line::from(right), usize::from(width), false).remove(0);
        let reserve = right.width();
        let available = usize::from(width).saturating_sub(reserve + 1);
        let clipped = visual_rows(Line::from(left), available, false).remove(0);
        let used = clipped.width();
        let mut clipped = clipped.spans;
        clipped.push(Span::styled(
            " ".repeat(usize::from(width).saturating_sub(used + reserve)),
            base,
        ));
        clipped.extend(right.spans);
        left = clipped;
    }
    Line::from(left)
}

fn merge_options(base: &serde_json::Value, specific: &serde_json::Value) -> serde_json::Value {
    let mut result = if base.is_object() {
        base.clone()
    } else {
        serde_json::json!({})
    };
    if let Some(fields) = specific.as_object() {
        if !result.is_object() {
            result = serde_json::json!({});
        }
        for (key, value) in fields {
            result[key] = if value.is_object() {
                merge_options(&result[key], value)
            } else {
                value.clone()
            };
        }
    }
    result
}

fn panel_inner_width(options: &serde_json::Value, width: u16) -> u16 {
    let width = if options["border"]["kind"].as_str().unwrap_or("none") != "none" && width >= 2 {
        width - 2
    } else {
        width
    };
    let padding = |side: &str| options["padding"][side].as_u64().unwrap_or(0).min(64) as usize;
    let left = padding("left").min(usize::from(width).saturating_sub(1));
    let right = padding("right").min(usize::from(width).saturating_sub(left + 1));
    let marker = options["marker"]["text"].as_str().unwrap_or("");
    let marker_width = Line::raw(marker).width();
    let gutter = if marker.is_empty()
        || marker_width + 1 >= usize::from(width).saturating_sub(left + right)
    {
        0
    } else {
        marker_width + 1
    };
    usize::from(width)
        .saturating_sub(left + right + gutter)
        .max(1) as u16
}

fn panel(
    content: Vec<Line<'static>>,
    options: &serde_json::Value,
    width: u16,
    theme: &crate::theme::Theme,
    inherited: ratatui::style::Style,
) -> Vec<Line<'static>> {
    let kind = options["border"]["kind"].as_str().unwrap_or("none");
    if kind == "none" || width < 2 {
        return panel_body(content, options, width, theme, inherited);
    }
    let style = theme
        .resolve_style(&options["style"], inherited)
        .unwrap_or(inherited);
    let border = theme
        .resolve_style(&options["border"]["style"], style)
        .unwrap_or(style);
    let (tl, tr, bl, br, h, v) = match kind {
        "rounded" => ("╭", "╮", "╰", "╯", "─", "│"),
        "double" => ("╔", "╗", "╚", "╝", "═", "║"),
        _ => ("┌", "┐", "└", "┘", "─", "│"),
    };
    let mut out = vec![Line::styled(
        format!("{tl}{}{tr}", h.repeat(usize::from(width - 2))),
        border,
    )];
    for line in panel_body(content, options, width - 2, theme, style) {
        let line_style = line.style;
        let mut spans = vec![Span::styled(v, border)];
        spans.extend(line.spans.into_iter().map(|span| {
            let combined = line_style.patch(span.style);
            span.style(combined)
        }));
        spans.push(Span::styled(v, border));
        out.push(Line::from(spans));
    }
    out.push(Line::styled(
        format!("{bl}{}{br}", h.repeat(usize::from(width - 2))),
        border,
    ));
    out
}

/// Per-frame time spent laying out estimated (stale) entries in the
/// background; visible refills and changed cards are not limited.
const REFILL_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);
/// Background refills per idle frame regardless of budget (progress floor).
const MIN_REFILL: usize = 16;
/// Upper bound on stale entries offered to one frame.
const MAX_REFILL: usize = 4096;

/// Apply the height changes of one refill pass. `pending` holds
/// `(entry index, delta)` ascending; `laid_out` (ascending) are the entries
/// laid out this pass, whose `card_rows` were written from already-shifted
/// bases. One pass over `row_ends[first..]` and one over `cached_calls`,
/// however many entries changed height.
fn shift_rows(
    row_ends: &mut [usize],
    card_rows: &mut std::collections::HashMap<String, usize>,
    cached_calls: &std::collections::HashMap<String, usize>,
    pending: &[(usize, isize)],
    laid_out: &[usize],
) {
    let Some(&(first, _)) = pending.first() else {
        return;
    };
    let mut next = 0;
    let mut sum: isize = 0;
    for (index, end) in row_ends.iter_mut().enumerate().skip(first) {
        while next < pending.len() && pending[next].0 <= index {
            sum = sum.saturating_add(pending[next].1);
            next += 1;
        }
        *end = end.saturating_add_signed(sum);
    }
    let prefix: Vec<isize> = pending
        .iter()
        .scan(0isize, |sum, (_, delta)| {
            *sum = sum.saturating_add(*delta);
            Some(*sum)
        })
        .collect();
    for (call, &index) in cached_calls {
        if index <= first || laid_out.binary_search(&index).is_ok() {
            continue;
        }
        let above = pending.partition_point(|(i, _)| *i < index);
        if let (Some(shift), Some(row)) = (
            above.checked_sub(1).map(|n| prefix[n]),
            card_rows.get_mut(call),
        ) {
            *row = row.saturating_add_signed(shift);
        }
    }
}

/// Width-only relayout: rescale every height from `old_width` to `width`
/// in index order (the `estimate_rows` rule, without id lookups) and
/// re-derive `card_rows`. Returns the first entry of the window
/// (`target` rows from the bottom) that the caller lays out exactly.
fn rescale_rows(
    row_ends: &mut [usize],
    card_rows: &mut std::collections::HashMap<String, usize>,
    cached_calls: &std::collections::HashMap<String, usize>,
    old_width: u16,
    width: u16,
    target: usize,
) -> usize {
    let (old, new) = (usize::from(old_width), usize::from(width.max(1)));
    let (mut previous, mut total) = (0, 0);
    for end in row_ends.iter_mut() {
        let rows = *end - previous;
        previous = *end;
        total += if rows == 0 || old == new {
            rows
        } else {
            (rows * old / new).max(1)
        };
        *end = total;
    }
    let mut start = row_ends.len();
    while start > 0 && total - start.checked_sub(1).map_or(0, |i| row_ends[i]) < target {
        start -= 1;
    }
    for (call, &index) in cached_calls {
        if let Some(row) = card_rows.get_mut(call) {
            *row = index.checked_sub(1).map_or(0, |i| row_ends[i]);
        }
    }
    start
}

/// Signed `last - current` scroll movement (rows the view start moves down).
fn scroll_delta(last: usize, current: usize) -> isize {
    if last >= current {
        isize::try_from(last - current).unwrap_or(isize::MAX)
    } else {
        isize::try_from(current - last).map_or(isize::MIN, |d| -d)
    }
}

fn visual_rows(line: Line<'static>, width: usize, wrap: bool) -> Vec<Line<'static>> {
    visual_rows_limited(line, width, wrap, usize::MAX)
}

fn visual_rows_limited(
    line: Line<'static>,
    width: usize,
    wrap: bool,
    limit: usize,
) -> Vec<Line<'static>> {
    if limit == 0 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut spans = Vec::new();
    let mut used = 0;
    for span in line.spans {
        let style = line.style.patch(span.style);
        // Fast path: a printable-ASCII span that fits whole needs no
        // grapheme split (one cell per byte).
        let content = span.content.as_ref();
        let printable = content.bytes().all(|b| (0x20..0x7f).contains(&b));
        if printable && used + content.len() <= width {
            used += content.len();
            match spans.last_mut() {
                Some(Span {
                    style: last,
                    content: text,
                }) if *last == style => text.to_mut().push_str(content),
                _ => spans.push(Span::styled(span.content, style)),
            }
            continue;
        }
        // Ratatui's grapheme iterator keeps combining marks and joined glyphs together.
        for grapheme in span.styled_graphemes(line.style) {
            let cells = unicode_width::UnicodeWidthStr::width(grapheme.symbol);
            if used + cells > width {
                if !wrap {
                    rows.push(Line::from(spans));
                    return rows;
                }
                if used > 0 {
                    rows.push(Line::from(std::mem::take(&mut spans)));
                    if rows.len() == limit {
                        return rows;
                    }
                    used = 0;
                }
            }
            if cells > width {
                continue;
            }
            // Coalesce same-style graphemes: one Span per grapheme multiplies
            // allocations and per-span render work by the row width.
            match spans.last_mut() {
                Some(last) if last.style == grapheme.style => {
                    last.content.to_mut().push_str(grapheme.symbol);
                }
                _ => spans.push(Span::styled(grapheme.symbol.to_owned(), grapheme.style)),
            }
            used += cells;
        }
    }
    rows.push(Line::from(spans));
    rows
}

fn message_rows(
    content: Vec<Line<'static>>,
    options: &serde_json::Value,
    width: u16,
) -> Vec<Line<'static>> {
    let limit = match options["display"].as_str() {
        Some("collapsed") => 0,
        Some("preview") => options["preview_lines"].as_u64().unwrap_or(3).min(10000) as usize,
        _ => return content,
    };
    let inner = usize::from(panel_inner_width(options, width));
    let mut rows = Vec::new();
    for line in content {
        let remaining = limit.saturating_sub(rows.len());
        if remaining == 0 {
            break;
        }
        rows.extend(visual_rows_limited(line, inner, true, remaining));
    }
    rows
}

fn panel_body(
    mut content: Vec<Line<'static>>,
    options: &serde_json::Value,
    width: u16,
    theme: &crate::theme::Theme,
    inherited: ratatui::style::Style,
) -> Vec<Line<'static>> {
    use ratatui::style::Style;
    let style = if options["style"].is_null() {
        inherited
    } else {
        theme
            .resolve_style(&options["style"], inherited)
            .unwrap_or(inherited)
    };
    let padding = |side: &str| options["padding"][side].as_u64().unwrap_or(0).min(64) as usize;
    if width == 0 {
        return Vec::new();
    }
    let left = padding("left").min(usize::from(width).saturating_sub(1));
    let right = padding("right").min(usize::from(width).saturating_sub(left + 1));
    let marker = options["marker"]["text"].as_str().unwrap_or("");
    let marker_width = Line::raw(marker).width();
    let gutter = if marker.is_empty()
        || marker_width + 1 >= usize::from(width).saturating_sub(left + right)
    {
        0
    } else {
        marker_width + 1
    };
    let inner = usize::from(width)
        .saturating_sub(left + right + gutter)
        .max(1);
    let marker_style = theme
        .resolve_style(&options["marker"]["style"], style)
        .unwrap_or(style);
    if let Some(label) = options["label"]["text"].as_str() {
        let label_style = theme
            .resolve_style(&options["label"]["style"], style)
            .unwrap_or(style);
        content.insert(0, Line::styled(sanitize(label), label_style));
    }
    let mut output = Vec::new();
    for _ in 0..padding("top") {
        output.push(Line::styled(" ".repeat(width.into()), style));
    }
    let mut row_index = 0;
    for line in content {
        for row in visual_rows(line, inner, true) {
            let row = row.spans.into_iter().map(|span| {
                let patched = style.patch(span.style);
                span.style(patched)
            });
            let show_marker = row_index == 0 || options["marker"]["mode"] == "bar";
            let mut spans = vec![Span::styled(" ".repeat(left), style)];
            if gutter > 0 {
                spans.push(Span::styled(
                    if show_marker {
                        format!("{marker} ")
                    } else {
                        " ".repeat(gutter)
                    },
                    marker_style,
                ));
            }
            spans.extend(row);
            let used: usize = spans.iter().map(Span::width).sum();
            spans.push(Span::styled(
                " ".repeat(usize::from(width).saturating_sub(used)),
                style,
            ));
            output.push(Line::from(spans).style(Style::default()));
            row_index += 1;
        }
    }
    for _ in 0..padding("bottom") {
        output.push(Line::styled(" ".repeat(width.into()), style));
    }
    output
}

fn message_text(entry: &Entry) -> String {
    match entry {
        Entry::User { content, .. } | Entry::Assistant { content, .. } => content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        Entry::ToolResult { output, .. } => output.clone(),
        Entry::Compaction { summary, .. } => summary.clone(),
        Entry::Notice(text) => text.clone(),
    }
}

const SELECTION_KEYS: &[(&str, &[&str], &str)] = &[
    ("selection_previous", &["k", "up"], "previous"),
    ("selection_next", &["j", "down"], "next"),
    ("selection_scroll_up", &["ctrl+u", "pageup"], "scroll up"),
    (
        "selection_scroll_down",
        &["ctrl+d", "pagedown"],
        "scroll down",
    ),
    ("selection_copy", &["y"], "copy"),
    ("selection_editor", &["e"], "editor"),
    ("selection_toggle", &["enter", "space"], "expand"),
    ("selection_close", &["esc"], "close"),
];

impl Chat {
    /// True when a user-role entry resolves to `visible = false` and the
    /// show-hidden toggle is off. Selection/copy skip such rows.
    fn entry_hidden(&self, entry: &Entry) -> bool {
        let Entry::User { source, .. } = entry else {
            return false;
        };
        if self.show_hidden {
            return false;
        }
        let base = merge_options(&self.config["message"], &self.config["user"]);
        source_options(&base, source.as_ref())["visible"] == false
    }

    fn selectable(&self, entry: &Entry) -> bool {
        !message_text(entry).is_empty() && !self.entry_hidden(entry)
    }

    /// Independent interaction state backed by a host-published card cache.
    pub fn with_cards(cards: CardCache) -> Self {
        Self {
            cards,
            ..Default::default()
        }
    }

    fn selection_keys(&self, action: &str, defaults: &[&str]) -> Vec<String> {
        match &self.config["keys"][action] {
            serde_json::Value::Bool(false) => Vec::new(),
            serde_json::Value::String(key) => vec![key.clone()],
            _ => defaults.iter().map(|key| (*key).to_owned()).collect(),
        }
    }
}

impl Component for Chat {
    fn captures_input(&self) -> bool {
        self.selected_message.is_some()
    }

    fn bindings(&self) -> Vec<crate::keymaps::ComponentBinding> {
        if !self.config.is_object() {
            return Vec::new();
        }
        [
            ("select_message", "alt+m"),
            ("previous_thinking", "alt+p"),
            ("next_thinking", "alt+n"),
            ("toggle_thinking", "alt+t"),
            ("previous_tool", "alt+up"),
            ("next_tool", "alt+down"),
            ("toggle_tool", "ctrl+o"),
            ("toggle_hidden", "alt+i"),
        ]
        .into_iter()
        .filter_map(|(action, default)| {
            let value = &self.config["keys"][action];
            if value == false {
                return None;
            }
            crate::keys::Chord::parse(value.as_str().unwrap_or(default))
                .map(|chord| crate::keymaps::ComponentBinding { action, chord })
        })
        .collect()
    }

    fn on_key(
        &mut self,
        ctx: &Ctx<'_>,
        key: crossterm::event::KeyEvent,
    ) -> crate::component::KeyOutcome {
        if key.code == crossterm::event::KeyCode::Char('i')
            && key.modifiers.is_empty()
            && key.kind != crossterm::event::KeyEventKind::Release
        {
            let selected_call = self.selected_message.as_ref().and_then(|id| {
                ctx.model
                    .entry_ids
                    .iter()
                    .position(|entry| entry == id)
                    .and_then(|index| ctx.model.entries.get(index))
                    .and_then(|entry| match entry {
                        Entry::ToolResult { call, .. } => Some(call),
                        Entry::Assistant { content, .. } => {
                            content.iter().find_map(|part| match part {
                                ContentPart::ToolUse { call, name, .. }
                                    if name == "subagent" || name == "send_message" =>
                                {
                                    Some(call)
                                }
                                _ => None,
                            })
                        }
                        _ => None,
                    })
                    .or(Some(id))
            });
            if let Some(call) = selected_call.or(self.focused_call.as_ref()) {
                let durable = ctx.model.entries.iter().find_map(|entry| {
                    if let Entry::Assistant { content, .. } = entry {
                        content.iter().find_map(|part| match part {
                            ContentPart::ToolUse {
                                call: id,
                                name,
                                args,
                            } if id == call => Some((name.as_str(), args.clone())),
                            _ => None,
                        })
                    } else {
                        None
                    }
                });
                let tool = durable.or_else(|| {
                    let live = ctx.model.live.as_ref()?;
                    let (_, name) = live.running_tools.iter().find(|(id, _)| id == call)?;
                    let args = live
                        .tool_args
                        .iter()
                        .find(|(id, _)| id == call)
                        .and_then(|(_, args)| serde_json::from_str(args).ok())
                        .unwrap_or_default();
                    Some((name.as_str(), args))
                });
                if let Some(("subagent" | "send_message", args)) = tool {
                    return crate::component::KeyOutcome::act(vec![crate::app::Action::Custom(
                        "agents:inspect".into(),
                        serde_json::json!({"session":ctx.model.session,"call":call,"target":args["agent_id"]}),
                    )]);
                }
            }
        }
        if let Some(id) = self.selected_message.clone() {
            use crate::app::Action;
            use crate::component::KeyOutcome;
            if self.session.as_ref() != Some(&ctx.model.session) {
                self.selected_message = None;
                return KeyOutcome::consumed();
            }
            let selected_action = SELECTION_KEYS.iter().find_map(|(action, defaults, _)| {
                self.selection_keys(action, defaults)
                    .iter()
                    .any(|value| {
                        crate::keys::Chord::parse(value).is_some_and(|chord| {
                            crate::keymaps::ComponentBinding { action, chord }.matches_key(&key)
                        })
                    })
                    .then_some(*action)
            });
            if ctx
                .model
                .live
                .as_ref()
                .is_some_and(|live| live.running_tools.iter().any(|(call, _)| call == &id))
            {
                match selected_action {
                    Some("selection_close") => self.selected_message = None,
                    Some("selection_toggle") => {
                        let expanded = self.expanded.get(&id).copied().unwrap_or(false);
                        self.expanded.insert(id.clone(), !expanded);
                        self.message_scroll = 0;
                    }
                    _ => {}
                }
                return KeyOutcome::consumed();
            }
            let targets: Vec<_> = ctx
                .model
                .entry_ids
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    ctx.model
                        .entries
                        .get(*i)
                        .is_some_and(|entry| self.selectable(entry))
                })
                .collect();
            let Some(index) = targets.iter().position(|(_, target)| **target == id) else {
                self.selected_message = None;
                return KeyOutcome::consumed();
            };
            let selected_action = SELECTION_KEYS.iter().find_map(|(action, defaults, _)| {
                self.selection_keys(action, defaults)
                    .iter()
                    .any(|value| {
                        crate::keys::Chord::parse(value).is_some_and(|chord| {
                            crate::keymaps::ComponentBinding { action, chord }.matches_key(&key)
                        })
                    })
                    .then_some(*action)
            });
            match selected_action {
                Some("selection_close") => self.selected_message = None,
                Some("selection_previous") => {
                    self.selected_message = Some(targets[index.saturating_sub(1)].1.clone())
                }
                Some("selection_next") => {
                    self.selected_message =
                        Some(targets[(index + 1).min(targets.len() - 1)].1.clone())
                }
                Some("selection_scroll_down") => {
                    self.message_scroll = self.message_scroll.saturating_add(10)
                }
                Some("selection_scroll_up") => {
                    self.message_scroll = self.message_scroll.saturating_sub(10)
                }
                Some("selection_toggle") => {
                    if let Entry::ToolResult { call, .. } = &ctx.model.entries[targets[index].0] {
                        let expanded = self.expanded.get(call).copied().unwrap_or(false);
                        self.expanded.insert(call.clone(), !expanded);
                    } else if matches!(
                        &ctx.model.entries[targets[index].0],
                        Entry::Compaction { .. }
                    ) {
                        let expanded = self
                            .expanded
                            .get(&id)
                            .copied()
                            .unwrap_or(self.config["compaction"]["display"] == "expanded");
                        self.expanded.insert(id.clone(), !expanded);
                    } else {
                        self.message_expanded = !self.message_expanded;
                    }
                    self.message_scroll = 0;
                }
                Some("selection_copy" | "selection_editor") => {
                    let text = message_text(&ctx.model.entries[targets[index].0]);
                    let action = if selected_action == Some("selection_copy") {
                        "terminal:copy-text"
                    } else {
                        "terminal:view-message"
                    };
                    return KeyOutcome::act(vec![Action::Custom(
                        action.into(),
                        serde_json::json!({"text":text,"editor":self.config["editor"]}),
                    )]);
                }
                _ => {}
            }
            if self.selected_message.as_ref() != Some(&id) {
                self.message_scroll = 0;
            }
            return KeyOutcome::consumed();
        }
        let action = self
            .bindings()
            .into_iter()
            .find(|binding| binding.matches_key(&key))
            .map(|binding| binding.action);
        action.map_or_else(crate::component::KeyOutcome::pass, |action| {
            self.on_binding(ctx, action)
        })
    }

    fn on_binding(&mut self, ctx: &Ctx<'_>, action: &str) -> crate::component::KeyOutcome {
        use crate::component::KeyOutcome;
        if action == "noop" {
            return KeyOutcome::consumed();
        }
        if !self.config.is_object() {
            return KeyOutcome::pass();
        }
        if self.session.as_ref() != Some(&ctx.model.session) {
            self.session = Some(ctx.model.session.clone());
            self.scroll_anchor = None;
            self.live_scroll_anchor = None;
            self.durable_stamp = None;
            self.entry_cache.clear();
            self.evicted.clear();
            self.stale.clear();
            self.resident_bytes.clear();
            self.retained_bytes = 0;
            self.focused_call = None;
            self.expanded.clear();
            self.thinking_expanded.clear();
            self.focused_thinking = None;
            self.card_rows.clear();
        }
        if action == "toggle_hidden" {
            self.show_hidden = !self.show_hidden;
            // Visibility isn't in the durable stamp; force a re-walk. The
            // per-entry cache key includes `show_hidden` for user rows.
            // Drop a selection that just became hidden.
            self.durable_stamp = None;
            if let Some(id) = &self.selected_message {
                let hidden = ctx
                    .model
                    .entry_ids
                    .iter()
                    .position(|entry_id| entry_id == id)
                    .and_then(|i| ctx.model.entries.get(i))
                    .is_some_and(|entry| self.entry_hidden(entry));
                if hidden {
                    self.selected_message = None;
                }
            }
            return KeyOutcome::consumed();
        }
        if action == "select_message" {
            // Selection navigates transcript entries, not temporary live tool IDs.
            // A live call has no entry row and would lose focus on the next redraw.
            self.selected_message = ctx
                .model
                .entry_ids
                .iter()
                .enumerate()
                .rev()
                .find(|(i, _)| {
                    ctx.model
                        .entries
                        .get(*i)
                        .is_some_and(|entry| self.selectable(entry))
                })
                .map(|(_, id)| id.clone());
            self.message_expanded = true;
            self.message_scroll = 0;
            return KeyOutcome::consumed();
        }
        let matched = |name: &str| action == name;
        let previous_thinking = matched("previous_thinking");
        let next_thinking = matched("next_thinking");
        if matched("toggle_thinking") || previous_thinking || next_thinking {
            let mut targets: Vec<_> = ctx
                .model
                .entries
                .iter()
                .enumerate()
                .filter_map(|(entry_index, entry)| match entry {
                    Entry::Assistant { content, .. } => Some((entry_index, content)),
                    _ => None,
                })
                .enumerate()
                .flat_map(|(ordinal, (entry_index, content))| {
                    let assistant_index = ctx
                        .model
                        .assistant_ids
                        .get(&entry_index)
                        .copied()
                        .unwrap_or(ordinal);
                    content
                        .iter()
                        .filter(|part| matches!(part, ContentPart::Thinking { .. }))
                        .enumerate()
                        .map(move |(thinking_index, _)| (assistant_index, thinking_index))
                })
                .collect();
            if ctx
                .model
                .live
                .as_ref()
                .is_some_and(|live| !live.thinking.is_empty())
            {
                targets.push((
                    ctx.model.live_assistant_id.unwrap_or_else(|| {
                        ctx.model.next_assistant_id.max(
                            ctx.model
                                .entries
                                .iter()
                                .filter(|entry| matches!(entry, Entry::Assistant { .. }))
                                .count(),
                        )
                    }),
                    0,
                ));
            }
            if targets.is_empty() || self.config["thinking"]["visible"] == false {
                return KeyOutcome::pass();
            }
            let current = targets
                .iter()
                .position(|target| Some(*target) == self.focused_thinking);
            let index = match current {
                None => targets.len() - 1,
                Some(i) if previous_thinking => i.saturating_sub(1),
                Some(i) if next_thinking => (i + 1).min(targets.len() - 1),
                Some(i) => i,
            };
            let target = Some(targets[index]);
            self.focused_thinking = target;
            if !previous_thinking && !next_thinking {
                let expanded = self
                    .thinking_expanded
                    .entry(targets[index])
                    .or_insert(self.config["thinking"]["display"] == "expanded");
                *expanded = !*expanded;
            }
            return KeyOutcome::consumed();
        }
        let previous = matched("previous_tool");
        let next = matched("next_tool");
        let toggle = matched("toggle_tool");
        if !previous && !next && !toggle {
            return KeyOutcome::pass();
        }
        let mut calls: Vec<_> = ctx
            .model
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::ToolResult {
                    call,
                    name,
                    is_error,
                    ..
                } => Some((call, name, *is_error)),
                _ => None,
            })
            .collect();
        if let Some(live) = &ctx.model.live {
            calls.extend(
                live.running_tools
                    .iter()
                    .map(|(call, name)| (call, name, false)),
            );
        }
        if calls.is_empty() {
            return KeyOutcome::pass();
        }
        let current = calls
            .iter()
            .position(|(call, _, _)| self.focused_call.as_ref() == Some(call));
        let index = match current {
            None => calls.len() - 1,
            Some(i) if previous => i.saturating_sub(1),
            Some(i) if next => (i + 1).min(calls.len() - 1),
            Some(i) => i,
        };
        let (call, name, is_error) = calls[index];
        self.focused_call = Some(call.clone());
        if toggle {
            let options = merge_options(&self.config["tool"], &self.config["tools"][name]);
            let options = merge_options(
                &options,
                &options["states"][if ctx.model.cancelled_tools.contains(call) {
                    "cancelled"
                } else if is_error {
                    "error"
                } else {
                    "success"
                }],
            );
            let default = options["display"] == "expanded";
            let expanded = self.expanded.entry(call.clone()).or_insert(default);
            *expanded = !*expanded;
        }
        if let Some(row) = self.card_rows.get(call) {
            let target = if toggle {
                let mut probe = Chat {
                    cards: self.cards.clone(),
                    config: self.config.clone(),
                    focused_call: self.focused_call.clone(),
                    expanded: self.expanded.clone(),
                    session: self.session.clone(),
                    thinking_expanded: self.thinking_expanded.clone(),
                    card_rows: Default::default(),
                    total_rows: 0,
                    viewport_height: 0,
                    focused_thinking: self.focused_thinking,
                    last_area: self.last_area,
                    exact_layout: true,
                    ..Default::default()
                };
                // Measure changed layout before choosing an offset; old row counts
                // cannot anchor a card whose expanded height just changed.
                let area = self.last_area;
                let mut buffer = Buffer::empty(area);
                probe.render(ctx, area, &mut buffer);
                probe.total_rows.saturating_sub(
                    probe
                        .card_rows
                        .get(call)
                        .copied()
                        .unwrap_or(*row)
                        .saturating_add(self.viewport_height),
                )
            } else {
                self.total_rows
                    .saturating_sub(row.saturating_add(self.viewport_height))
            };
            let current = ctx.model.scroll_from_bottom;
            let action = if target >= current {
                crate::app::Action::ScrollUp(target - current)
            } else {
                crate::app::Action::ScrollDown(current - target)
            };
            return KeyOutcome::act(vec![action]);
        }
        KeyOutcome::consumed()
    }

    fn on_action(&mut self, _ctx: &Ctx<'_>, name: &str, payload: &serde_json::Value) {
        if name == "chat:messagebox-config" {
            self.config = payload.clone();
        }
    }

    fn name(&self) -> &str {
        "chat"
    }

    fn height(&self, _ctx: &Ctx<'_>, _width: u16) -> Option<u16> {
        None // fill
    }

    fn render(&mut self, ctx: &Ctx<'_>, area: Rect, buf: &mut Buffer) {
        if self.session.as_ref() != Some(&ctx.model.session) {
            self.selected_message = None;
        }
        if self
            .selected_message
            .as_ref()
            .is_some_and(|id| !ctx.model.entry_ids.contains(id))
        {
            self.selected_message = None;
        }
        if self.session.as_ref() != Some(&ctx.model.session) {
            self.session = Some(ctx.model.session.clone());
            self.scroll_anchor = None;
            self.live_scroll_anchor = None;
            self.durable_stamp = None;
            self.entry_cache.clear();
            self.evicted.clear();
            self.stale.clear();
            self.resident_bytes.clear();
            self.retained_bytes = 0;
            self.focused_call = None;
            self.expanded.clear();
            self.thinking_expanded.clear();
            self.focused_thinking = None;
            self.card_rows.clear();
        }
        self.last_area = area;
        let mut render_area = area;
        if self.config.is_object() {
            use ratatui::widgets::{Block, BorderType, Borders, Widget};
            let style = ctx
                .theme
                .resolve_style(&self.config["style"], ratatui::style::Style::default())
                .unwrap_or_default();
            buf.set_style(area, style);
            let kind = self.config["border"]["kind"].as_str().unwrap_or("none");
            if kind != "none" {
                let border_style = ctx
                    .theme
                    .resolve_style(&self.config["border"]["style"], style)
                    .unwrap_or(style);
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_style)
                    .border_type(match kind {
                        "rounded" => BorderType::Rounded,
                        "double" => BorderType::Double,
                        _ => BorderType::Plain,
                    });
                render_area = block.inner(area);
                block.render(area, buf);
            }
            let pad =
                |side: &str| self.config["padding"][side].as_u64().unwrap_or(0).min(64) as u16;
            let left = pad("left").min(render_area.width);
            let top = pad("top").min(render_area.height);
            render_area.x += left;
            render_area.y += top;
            render_area.width = render_area
                .width
                .saturating_sub(left)
                .saturating_sub(pad("right"));
            render_area.height = render_area
                .height
                .saturating_sub(top)
                .saturating_sub(pad("bottom"));
        }
        let area = if self.selected_message.is_some() && render_area.height > 1 {
            use ratatui::widgets::{Paragraph, Widget};
            let hint = SELECTION_KEYS
                .iter()
                .filter_map(|(action, defaults, label)| {
                    self.selection_keys(action, defaults)
                        .first()
                        .map(|key| format!("{key} {label}"))
                })
                .collect::<Vec<_>>()
                .join(" · ");
            Paragraph::new(hint).style(ctx.theme.dim).render(
                Rect::new(render_area.x, render_area.y, render_area.width, 1),
                buf,
            );
            Rect::new(
                render_area.x,
                render_area.y + 1,
                render_area.width,
                render_area.height - 1,
            )
        } else {
            render_area
        };
        let marker = self.config["selection"]["marker"]["text"]
            .as_str()
            .unwrap_or("▎");
        let gutter =
            if self.selected_message.is_some() && self.config["selection"]["marker"] != false {
                (unicode_width::UnicodeWidthStr::width(marker) as u16)
                    .saturating_add(1)
                    .min(area.width.saturating_sub(1))
            } else {
                0
            };
        let marker_x = area.x;
        let area = Rect::new(
            area.x + gutter,
            area.y,
            area.width.saturating_sub(gutter),
            area.height,
        );
        let width = area.width;
        let theme = ctx.theme;
        let mut lines: Vec<Line<'static>> = Vec::new();
        let configured = self.config.as_object().is_some_and(|o| !o.is_empty());
        let background = theme
            .resolve_style(&self.config["style"], ratatui::style::Style::default())
            .unwrap_or_default();
        if configured {
            buf.set_style(area, background);
        }

        let card_revision = self.cards.revision();
        let stamp = format!(
            "{}:{}:{}:{}:{:?}:{:?}:{:?}:{:?}:{}",
            ctx.model.session,
            ctx.model.history_revision,
            ctx.model.entries.len(),
            card_revision,
            self.focused_call,
            self.expanded,
            self.focused_thinking,
            self.thinking_expanded,
            self.show_hidden
        );
        let view = format!(
            "{}:{:?}:{:?}:{:?}:{:?}:{}",
            self.cards.revision(),
            self.focused_call,
            self.expanded,
            self.focused_thinking,
            self.thinking_expanded,
            self.show_hidden
        );
        let append_only = self.durable_stamp.is_some()
            && ctx.model.history_epoch != 0
            && self.cache_epoch == ctx.model.history_epoch
            && self.cache_view == view
            && self.entry_cache.len() == self.cached_ids.len()
            && self.entry_cache.len() <= ctx.model.entry_ids.len()
            && self.cache_width == width
            && self.cache_theme.as_ref() == Some(theme)
            && self.cache_config == self.config;
        let base_unchanged = self.refill.is_empty()
            && ctx.model.history_revision != 0
            && self.cache_epoch == ctx.model.history_epoch
            && self.durable_stamp.as_ref() == Some(&stamp)
            && self.cache_width == width
            && self.cache_theme.as_ref() == Some(theme)
            && self.cache_config == self.config;
        let interaction = format!(
            "{:?}:{:?}:{:?}:{:?}",
            self.focused_call, self.expanded, self.focused_thinking, self.thinking_expanded
        );
        let selective = self.durable_stamp.is_some()
            && ctx.model.history_revision != 0
            && self.cache_show_hidden == self.show_hidden
            && self.cache_history_revision == ctx.model.history_revision
            && self.cache_epoch == ctx.model.history_epoch
            && self.entry_cache.len() == ctx.model.entries.len()
            && self.cache_width == width
            && self.cache_theme.as_ref() == Some(theme)
            && self.cache_config == self.config;
        let dirty = if selective {
            self.cards
                .changes_since(self.cache_card_revision)
                .and_then(|calls| {
                    calls
                        .iter()
                        .all(|call| self.cached_calls.contains_key(call))
                        .then_some(calls)
                })
        } else {
            None
        };
        // Progressive layout: on frames that touch at most some cards (none
        // or a few dirty ones), lay out a batch of estimated (stale) entries
        // too, newest first. Dirty cards are laid out first (required) and
        // the batch takes what is left of the budget, so a card that
        // changes every frame (spinner, progress) cannot starve the refill.
        let progressive: Vec<usize> = if !self.stale.is_empty() && dirty.is_some() {
            self.stale
                .iter()
                .rev()
                .take(self.refill_batch.max(MIN_REFILL))
                .copied()
                .collect()
        } else {
            Vec::new()
        };
        let unchanged = base_unchanged && progressive.is_empty();
        let mut durable_rows = self.row_ends.last().copied().unwrap_or(0);
        let mut assistant_count = ctx.model.next_assistant_id;
        if !unchanged {
            let partial = dirty.is_some();
            // Width-only change (same history, view state, theme and config):
            // entry order, ids, calls and tool args are unchanged, so only
            // heights are rescaled and the window near the viewport laid out.
            let relayout = !append_only
                && !partial
                && !self.exact_layout
                && ctx.model.history_revision != 0
                && self.durable_stamp.as_ref() == Some(&stamp)
                && self.cache_epoch == ctx.model.history_epoch
                && self.entry_cache.len() == ctx.model.entries.len()
                && self.row_ends.len() == ctx.model.entries.len()
                && self.cached_ids.len() == ctx.model.entries.len()
                && self.cache_width != width
                && self.cache_theme.as_ref() == Some(theme)
                && self.cache_config == self.config;
            let start_entry = if append_only || partial {
                self.entry_cache.len()
            } else {
                0
            };
            if !append_only && !partial && !relayout {
                self.cache_args.clear();
            }
            let args_from = if relayout {
                ctx.model.entries.len()
            } else {
                start_entry
            };
            for entry in &ctx.model.entries[args_from..] {
                if let Entry::Assistant { content, .. } = entry {
                    for part in content {
                        if let ContentPart::ToolUse { call, args, .. } = part {
                            self.cache_args.insert(call.clone(), args.clone());
                        }
                    }
                }
            }
            let tool_args = &self.cache_args;
            let old_layout: Option<OldLayout> =
                (!append_only && !partial && !self.exact_layout && !relayout).then(|| {
                    (
                        self.cache_width,
                        std::mem::take(&mut self.cached_positions),
                        self.row_ends.clone(),
                    )
                });
            let relayout_window = relayout.then(|| {
                let height = usize::from(area.height);
                let start = rescale_rows(
                    &mut self.row_ends,
                    &mut self.card_rows,
                    &self.cached_calls,
                    self.cache_width,
                    width,
                    ctx.model.scroll_from_bottom.saturating_add(2 * height),
                );
                // A scrolled view is placed by its anchor (see the anchor
                // block below), not by the offset from the bottom, so lay
                // out ±2 screens around the anchor instead of everything
                // between it and the bottom (O(scroll) at the top of a long
                // session).
                let anchored = (ctx.model.scroll_from_bottom != 0
                    && self.last_scroll != 0
                    && self.live_scroll_anchor.is_none())
                .then_some(self.scroll_anchor.as_ref())
                .flatten()
                .and_then(|(id, row)| {
                    let index = *self.cached_positions.get(id)?;
                    Some(index.checked_sub(1).map_or(0, |i| self.row_ends[i]) + row)
                });
                let (start, end) = match anchored {
                    Some(row) => (
                        self.row_ends
                            .partition_point(|end| *end <= row.saturating_sub(2 * height)),
                        (self
                            .row_ends
                            .partition_point(|end| *end < row.saturating_add(3 * height))
                            + 1)
                        .min(self.row_ends.len()),
                    ),
                    None => (start, self.row_ends.len()),
                };
                // Rows outside the window are estimates until refilled; all
                // cached rows are for the old width.
                for cached in &mut self.entry_cache {
                    if !cached.1.is_empty() || !cached.2.is_empty() {
                        *cached = (0, String::new(), Vec::new());
                    }
                }
                self.resident_bytes.clear();
                self.retained_bytes = 0;
                self.evicted.clear();
                self.evicted
                    .extend((0..start).chain(end..self.row_ends.len()));
                self.stale = (0..start).chain(end..self.row_ends.len()).collect();
                self.cache_width = width;
                (start, end)
            });
            let relayout_start = relayout_window.map(|(start, _)| start);
            if !relayout
                && (self.cache_width != width
                    || self.cache_theme.as_ref() != Some(theme)
                    || self.cache_config != self.config)
            {
                self.entry_cache.clear();
                self.evicted.clear();
                self.stale.clear();
                self.resident_bytes.clear();
                self.retained_bytes = 0;
                self.cache_width = width;
                self.cache_theme = Some(theme.clone());
                self.cache_config = self.config.clone();
            }
            // A full rebuild lays out only the entries near the viewport.
            // Off-window entries keep valid cached rows; misses (first load,
            // width/theme/config change) get estimated heights and are
            // refilled when they scroll into view or in later frames.
            let entry_id = |index: usize| ctx.model.entry_ids.get(index).map_or("", String::as_str);
            let window_start = if let Some(start) = relayout_start {
                start
            } else if old_layout.is_some() {
                let target = ctx
                    .model
                    .scroll_from_bottom
                    .saturating_add(2 * usize::from(area.height));
                let mut rows = 0;
                let mut start = ctx.model.entries.len();
                while start > 0 && rows < target {
                    start -= 1;
                    rows += estimate_rows(
                        &ctx.model.entries[start],
                        entry_id(start),
                        width,
                        old_layout.as_ref(),
                    );
                }
                start
            } else {
                0
            };
            if append_only {
                for (index, id) in ctx.model.entry_ids.iter().enumerate().skip(start_entry) {
                    self.cached_positions.insert(id.clone(), index);
                }
                self.cached_ids
                    .extend_from_slice(&ctx.model.entry_ids[start_entry..]);
            } else if !relayout && self.cached_ids != ctx.model.entry_ids {
                // Reordered slots cannot retain eviction indexes from the old order.
                if !self.evicted.is_empty() {
                    self.entry_cache.clear();
                    self.evicted.clear();
                    self.stale.clear();
                }
                let old = std::mem::take(&mut self.entry_cache);
                let mut by_id: std::collections::HashMap<_, _> =
                    self.cached_ids.iter().cloned().zip(old).collect();
                self.entry_cache = ctx
                    .model
                    .entry_ids
                    .iter()
                    .map(|id| {
                        // Unknown ids get a placeholder whose empty state key
                        // never matches, so skip hashing the entry here.
                        by_id
                            .remove(id)
                            .unwrap_or_else(|| (0, String::new(), Vec::new()))
                    })
                    .collect();
                self.cached_ids = ctx.model.entry_ids.clone();
            }
            if !append_only && !partial && !relayout {
                self.cached_positions = self
                    .cached_ids
                    .iter()
                    .enumerate()
                    .map(|(i, id)| (id.clone(), i))
                    .collect();
                self.cached_calls.clear();
                self.cached_assistants.clear();
            }
            self.entry_cache.truncate(ctx.model.entries.len());
            if !append_only && !partial && !relayout {
                self.resident_bytes.clear();
                self.retained_bytes = 0;
                self.row_ends.clear();
                self.card_rows.clear();
                self.stale.clear();
            }
            // Fallback ids for assistants missing from `assistant_ids`
            // count from the first laid-out entry.
            assistant_count = ctx.model.entries[..relayout_start.unwrap_or(0)]
                .iter()
                .filter(|entry| matches!(entry, Entry::Assistant { .. }))
                .count();
            let mut indices: Vec<usize> = if let Some(calls) = dirty {
                let mut indices: Vec<_> = calls
                    .iter()
                    .filter_map(|call| self.cached_calls.get(call).copied())
                    .collect();
                for call in self.expanded.keys().chain(self.cache_expanded.keys()) {
                    if self.expanded.get(call) != self.cache_expanded.get(call) {
                        indices.extend(
                            self.cached_calls
                                .get(call)
                                .or_else(|| self.cached_positions.get(call))
                                .copied(),
                        );
                    }
                }
                if self.focused_call != self.cache_focused_call {
                    for call in self
                        .focused_call
                        .iter()
                        .chain(self.cache_focused_call.iter())
                    {
                        indices.extend(self.cached_calls.get(call).copied());
                    }
                }
                for key in self
                    .thinking_expanded
                    .keys()
                    .chain(self.cache_thinking_expanded.keys())
                {
                    if self.thinking_expanded.get(key) != self.cache_thinking_expanded.get(key) {
                        indices.extend(self.cached_assistants.get(&key.0).copied());
                    }
                }
                if self.focused_thinking != self.cache_focused_thinking {
                    for key in self
                        .focused_thinking
                        .iter()
                        .chain(self.cache_focused_thinking.iter())
                    {
                        indices.extend(self.cached_assistants.get(&key.0).copied());
                    }
                }
                indices
            } else if let Some((start, end)) = relayout_window {
                (start..end).collect()
            } else {
                (start_entry..ctx.model.entries.len()).collect()
            };
            indices.extend(self.refill.iter().copied());
            // Everything but background (progressive) refills must be laid
            // out this frame; those stop once the frame budget is spent.
            let required: std::collections::HashSet<usize> = if progressive.is_empty() {
                Default::default()
            } else {
                indices.iter().copied().collect()
            };
            indices.extend(progressive.iter().copied());
            let forced: std::collections::HashSet<usize> = std::mem::take(&mut self.refill)
                .into_iter()
                .chain(progressive.iter().copied())
                .collect();
            indices.retain(|index| *index < ctx.model.entries.len());
            indices.sort_unstable();
            indices.dedup();
            let refill_started = std::time::Instant::now();
            #[cfg(test)]
            let budget = self.refill_budget.unwrap_or(REFILL_BUDGET);
            #[cfg(not(test))]
            let budget = REFILL_BUDGET;
            // Height changes of in-place entries, applied to `row_ends` and
            // `card_rows` once per frame (`flush_row_shifts`) instead of per
            // entry. `indices` is ascending, so every pending delta lies
            // above the current entry and shifts its base by `pending_sum`.
            let mut pending: Vec<(usize, isize)> = Vec::new();
            let mut pending_sum: isize = 0;
            let (mut background_laid, mut background_skipped) = (0usize, 0usize);
            // Entries laid out this frame (ascending); their `card_rows`
            // already include the pending shifts.
            let mut laid: Vec<usize> = Vec::new();
            for &entry_index in &indices {
                if !progressive.is_empty() && !required.contains(&entry_index) {
                    // Stale entries stay valid estimates; leaving one keeps
                    // its row slot (shifted by `pending`) untouched.
                    if background_laid >= MIN_REFILL && refill_started.elapsed() >= budget {
                        background_skipped += 1;
                        continue;
                    }
                    background_laid += 1;
                }
                laid.push(entry_index);
                let entry = &ctx.model.entries[entry_index];
                // Refills (visible or background) and dirty cards replace an
                // existing row slot; everything else appends a new one.
                let in_place = entry_index < self.row_ends.len();
                if !in_place && !pending.is_empty() {
                    shift_rows(
                        &mut self.row_ends,
                        &mut self.card_rows,
                        &self.cached_calls,
                        &std::mem::take(&mut pending),
                        &laid,
                    );
                    #[cfg(test)]
                    {
                        self.row_shift_passes += 1;
                    }
                    pending_sum = 0;
                }
                let base = if in_place {
                    entry_index
                        .checked_sub(1)
                        .map_or(0, |i| self.row_ends[i].saturating_add_signed(pending_sum))
                } else {
                    self.row_ends.last().copied().unwrap_or(0)
                };
                let old_height = if in_place {
                    self.row_ends[entry_index].saturating_add_signed(pending_sum) - base
                } else {
                    0
                };
                durable_rows = base;
                let assistant_index = ctx
                    .model
                    .assistant_ids
                    .get(&entry_index)
                    .copied()
                    .unwrap_or(assistant_count);
                if matches!(entry, Entry::Assistant { .. }) {
                    self.cached_assistants.insert(assistant_index, entry_index);
                    assistant_count += 1;
                }
                if let Entry::ToolResult { call, .. } = entry {
                    self.cached_calls.insert(call.clone(), entry_index);
                    self.card_rows.insert(call.clone(), durable_rows);
                }
                let evicted = self.evicted.remove(&entry_index);
                let deferrable = entry_index < window_start && !forced.contains(&entry_index);
                // Placeholders (empty state key) never hit; real keys are non-empty.
                let can_hit = !evicted
                    && self
                        .entry_cache
                        .get(entry_index)
                        .is_some_and(|(_, key, _)| !key.is_empty());
                // Rows that cannot hit skip hashing and state formatting when a
                // lazy rebuild only estimates them (both dominate big histories).
                let skip = !can_hit && deferrable;
                let state = if skip {
                    String::new()
                } else {
                    match entry {
                        Entry::ToolResult { call, .. } => format!(
                            "{:?}:{:?}:{}:{:?}:{:?}",
                            self.expanded.get(call),
                            self.focused_call.as_ref() == Some(call),
                            self.cards.call_revision(call),
                            ctx.model.tool_durations.get(call),
                            tool_args.get(call)
                        ),
                        Entry::Assistant { .. } => {
                            let mut expanded: Vec<_> = self
                                .thinking_expanded
                                .iter()
                                .filter(|(key, _)| key.0 == assistant_index)
                                .collect();
                            expanded.sort_by_key(|(key, _)| **key);
                            format!(
                                "{}:{:?}:{:?}",
                                assistant_index,
                                self.focused_thinking.filter(|key| key.0 == assistant_index),
                                expanded
                            )
                        }
                        Entry::Compaction { .. } => {
                            format!("{:?}", self.expanded.get(&ctx.model.entry_ids[entry_index]))
                        }
                        Entry::User { .. } => format!(
                            "{}:{}",
                            ctx.model.error_entries.contains(&entry_index),
                            self.show_hidden
                        ),
                        _ => format!("{}", ctx.model.error_entries.contains(&entry_index)),
                    }
                };
                let fingerprint = if skip { 0 } else { entry_fingerprint(entry) };
                let hit = can_hit
                    && self
                        .entry_cache
                        .get(entry_index)
                        .is_some_and(|(cached, key, _)| *cached == fingerprint && key == &state);
                if !hit && deferrable {
                    // Lazy rebuild: estimate this entry; refill lays it out later.
                    let rows =
                        estimate_rows(entry, entry_id(entry_index), width, old_layout.as_ref());
                    let placeholder = (0, String::new(), Vec::new());
                    if entry_index < self.entry_cache.len() {
                        self.entry_cache[entry_index] = placeholder;
                    } else {
                        self.entry_cache.push(placeholder);
                    }
                    self.evicted.insert(entry_index);
                    self.stale.insert(entry_index);
                    durable_rows += rows;
                    self.row_ends.push(durable_rows);
                    continue;
                }
                self.stale.remove(&entry_index);
                #[cfg(test)]
                {
                    self.entry_visits += 1;
                }
                if !hit {
                    lines.clear();
                    (|| {
                        let mut thinking_index = 0;
                        if configured {
                            if let Entry::Compaction { summary, shadowed } = entry {
                                let mut options =
                                    merge_options(&self.config["tool"], &self.config["compaction"]);
                                if self.expanded.get(&ctx.model.entry_ids[entry_index])
                                    == Some(&true)
                                {
                                    options["display"] = serde_json::json!("expanded");
                                }
                                if options["visible"] == false {
                                    return;
                                }
                                let inner_width = panel_inner_width(&options, width);
                                let header_style = theme
                                    .resolve_style(&options["header"]["style"], theme.tool_name)
                                    .unwrap_or(theme.tool_name);
                                let mut body = vec![Line::styled(
                                    format!("Conversation summary · {shadowed} earlier events"),
                                    header_style,
                                )];
                                body.extend(crate::core::render::render_markdown_configured(
                                    summary,
                                    inner_width,
                                    theme,
                                    &serde_json::Value::Null,
                                ));
                                let limit = match options["display"].as_str().unwrap_or("preview") {
                                    "collapsed" => 1,
                                    "expanded" => usize::MAX,
                                    _ => {
                                        options["preview_lines"].as_u64().unwrap_or(6).min(10000)
                                            as usize
                                            + 1
                                    }
                                };
                                let mut rows = Vec::new();
                                for line in body {
                                    let remaining = limit.saturating_sub(rows.len());
                                    if remaining == 0 {
                                        break;
                                    }
                                    rows.extend(visual_rows_limited(
                                        line,
                                        usize::from(inner_width),
                                        true,
                                        remaining,
                                    ));
                                }
                                lines.extend(panel(
                                    rows,
                                    &options,
                                    width,
                                    theme,
                                    background.patch(theme.tool_output),
                                ));
                                for _ in 0..options["spacing"].as_u64().unwrap_or(0).min(64) {
                                    lines.push(Line::styled(" ".repeat(width.into()), background));
                                }
                                return;
                            }
                            let role = match entry {
                                Entry::User { .. } => Some("user"),
                                Entry::Assistant { .. } => Some("assistant"),
                                Entry::Notice(_) => {
                                    Some(if ctx.model.error_entries.contains(&entry_index) {
                                        "error"
                                    } else {
                                        "notice"
                                    })
                                }
                                _ => None,
                            };
                            if let Some(role) = role {
                                let defaults = if role == "user" {
                                    serde_json::json!({"marker":{"text":">","mode":"first_line","style":"user_prefix"}})
                                } else {
                                    serde_json::json!({})
                                };
                                let options = merge_options(
                                    &merge_options(&defaults, &self.config["message"]),
                                    &self.config[role],
                                );
                                let options = match entry {
                                    Entry::User { source, .. } => {
                                        source_options(&options, source.as_ref())
                                    }
                                    _ => options,
                                };
                                if options["visible"] == false
                                    && !(self.show_hidden && matches!(entry, Entry::User { .. }))
                                {
                                    return;
                                }
                                let inner_width = panel_inner_width(&options, width);
                                let mut body = Vec::new();
                                match entry {
                                    Entry::User { content, .. }
                                    | Entry::Assistant { content, .. } => {
                                        for part in content {
                                            match part {
                                ContentPart::Text { text } if role == "assistant" => body.extend(crate::core::render::render_markdown_configured(text, inner_width, theme, &options["markdown"])),
                                ContentPart::Text { text } => body.extend(text.lines().map(|s| Line::raw(sanitize(s)))),
                                ContentPart::Thinking { text, .. } if !text.is_empty() && self.config["thinking"]["visible"] != false => {
                                    let mut options = merge_options(&serde_json::json!({"label":{"text":"Thinking"},"style":"thinking"}), &self.config["thinking"]);
                                    let key = (assistant_index, thinking_index);
                                    thinking_index += 1;
                                    if self.focused_thinking == Some(key) {
                                        options["marker"] = serde_json::json!({"text":">","mode":"first_line","style":"title"});
                                    }
                                    let expanded = self.thinking_expanded.get(&key).copied().unwrap_or(options["display"] == "expanded");
                                    let limit = if expanded { usize::MAX } else if options["display"] == "collapsed" { 0 } else { options["preview_lines"].as_u64().unwrap_or(3) as usize };
                                    let thinking_width = panel_inner_width(&options, inner_width);
                                    let rendered = crate::core::render::render_markdown_configured(text, thinking_width, theme, &options["markdown"]);
                                    let mut rows = Vec::new();
                                    for line in rendered {
                                        let remaining = limit.saturating_sub(rows.len());
                                        if remaining == 0 { break; }
                                        rows.extend(visual_rows_limited(line, usize::from(thinking_width), true, remaining));
                                    }
                                    body.extend(panel(rows, &options, inner_width, theme, background));
                                },
                                ContentPart::Image { attachment } => body.push(Line::raw(format!("[Image · {} × {} · {} bytes]", attachment.width, attachment.height, attachment.bytes))),
                                ContentPart::ToolUse { .. } => {},
                                _ => {},
                            }
                                        }
                                    }
                                    Entry::Compaction { summary, shadowed } => {
                                        body.push(Line::styled(format!("── {shadowed} earlier events compacted into a summary ──"), theme.dim));
                                        body.push(Line::default());
                                        body.extend(
                                            crate::core::render::render_markdown_configured(
                                                summary,
                                                inner_width,
                                                theme,
                                                &options["markdown"],
                                            ),
                                        );
                                    }
                                    Entry::Notice(text) => {
                                        body.extend(text.lines().map(|s| Line::raw(sanitize(s))))
                                    }
                                    _ => {}
                                }
                                let inherited = background.patch(match role {
                                    "user" => theme.user_message,
                                    "error" => theme.error,
                                    "notice" => theme.dim,
                                    _ => theme.assistant_text,
                                });
                                if !body.is_empty() {
                                    lines.extend(panel(
                                        message_rows(body, &options, width),
                                        &options,
                                        width,
                                        theme,
                                        inherited,
                                    ));
                                    for _ in 0..self.config["spacing"].as_u64().unwrap_or(1).min(64)
                                    {
                                        lines.push(Line::styled(
                                            " ".repeat(width.into()),
                                            background,
                                        ));
                                    }
                                }
                                return;
                            }
                        }
                        match entry {
                            Entry::User { content, .. } => {
                                lines.push(Line::default());
                                for part in content {
                                    if let ContentPart::Image { attachment } = part {
                                        lines.push(Line::raw(format!(
                                            "[Image · {} × {} · {} bytes]",
                                            attachment.width, attachment.height, attachment.bytes
                                        )));
                                    }
                                    if let ContentPart::Text { text } = part {
                                        // Wrap (not clip) under the 2-column prefix;
                                        // continuation rows are indented like the
                                        // following source lines.
                                        let body_width =
                                            usize::from(width).saturating_sub(2).max(1);
                                        for (i, l) in text.lines().enumerate() {
                                            let rows = visual_rows(
                                                Line::raw(sanitize(l)),
                                                body_width,
                                                true,
                                            );
                                            for (j, row) in rows.into_iter().enumerate() {
                                                let prefix =
                                                    if i == 0 && j == 0 { "> " } else { "  " };
                                                let mut spans = vec![Span::styled(
                                                    prefix.to_string(),
                                                    theme.user_prefix,
                                                )];
                                                spans.extend(row.spans);
                                                lines.push(Line::from(spans));
                                            }
                                        }
                                    }
                                }
                            }
                            Entry::Assistant { content, .. } => {
                                lines.push(Line::default());
                                for part in content {
                                    match part {
                                        ContentPart::Image { attachment } => {
                                            lines.push(Line::raw(format!(
                                                "[Image · {} × {} · {} bytes]",
                                                attachment.width,
                                                attachment.height,
                                                attachment.bytes
                                            )));
                                        }
                                        ContentPart::Text { text } => {
                                            lines.extend(render_markdown(text, width, theme));
                                        }
                                        ContentPart::Thinking { text, .. } => {
                                            for l in text.lines().take(3) {
                                                lines.push(Line::styled(
                                                    format!("· {}", sanitize(l)),
                                                    theme.thinking,
                                                ));
                                            }
                                        }
                                        ContentPart::ToolUse { call, name, .. } => {
                                            // A Lua card owns the whole render, its
                                            // own title line included — skip the
                                            // built-in header.
                                            if self.cards.contains(call) {
                                                continue;
                                            }
                                            lines.push(Line::from(vec![
                                                Span::styled("⚙ ".to_string(), theme.tool_name),
                                                Span::styled(sanitize(name), theme.tool_name),
                                            ]));
                                        }
                                    }
                                }
                            }
                            Entry::ToolResult {
                                call,
                                name,
                                output,
                                is_error,
                            } => {
                                if configured {
                                    self.card_rows.insert(call.clone(), durable_rows);
                                    let options = merge_options(
                                        &self.config["tool"],
                                        &self.config["tools"][name],
                                    );
                                    let mut options = merge_options(
                                        &options,
                                        &options["states"][if ctx
                                            .model
                                            .cancelled_tools
                                            .contains(call)
                                        {
                                            "cancelled"
                                        } else if *is_error {
                                            "error"
                                        } else {
                                            "success"
                                        }],
                                    );
                                    if options["visible"] == false {
                                        return;
                                    }
                                    if self.expanded.get(call) == Some(&true) {
                                        options["display"] = serde_json::json!("expanded");
                                    }
                                    if self.focused_call.as_ref() == Some(call) {
                                        options["marker"] = serde_json::json!({"text":">","mode":"first_line","style":"title"});
                                    }
                                    let inherited = background.patch(if *is_error {
                                        theme.error
                                    } else {
                                        theme.tool_output
                                    });
                                    let header_rows =
                                        if let Some(card) = self.cards.get(call) {
                                            usize::from(card.first().is_some_and(|row| {
                                                row.is_header || !row.structured
                                            }))
                                        } else {
                                            usize::from(options["header"]["visible"] != false)
                                        };
                                    let limit =
                                        match options["display"].as_str().unwrap_or("preview") {
                                            "collapsed" => header_rows,
                                            "expanded" => usize::MAX,
                                            _ => {
                                                options["preview_lines"]
                                                    .as_u64()
                                                    .unwrap_or(6)
                                                    .min(10000)
                                                    as usize
                                                    + header_rows
                                            }
                                        };
                                    let mut body = if let Some(card) = self.cards.get(call) {
                                        let inner = panel_inner_width(&options, width);
                                        let row_limit = if options["display"] == "collapsed" {
                                            1
                                        } else {
                                            usize::MAX
                                        };
                                        let mut rows = Vec::new();
                                        for row in card.iter().take(row_limit) {
                                            // Each physical code line occupies at least one
                                            // visual row. Keep one extra to detect truncation.
                                            let remaining =
                                                limit.saturating_add(1).saturating_sub(rows.len());
                                            let rendered = card_rows_limited(
                                                row.clone(),
                                                inner,
                                                theme,
                                                remaining,
                                            );
                                            if row.is_header {
                                                rows.extend(rendered.into_iter().map(|line| {
                                                    visual_rows(line, usize::from(inner), false)
                                                        .remove(0)
                                                }));
                                            } else {
                                                rows.extend(rendered);
                                            }
                                            if rows.len() > limit {
                                                break;
                                            }
                                        }
                                        rows
                                    } else {
                                        let mut rows = Vec::new();
                                        if options["header"]["visible"] != false {
                                            let mut title =
                                                if options["header"]["show_name"] == false {
                                                    String::new()
                                                } else {
                                                    sanitize(name)
                                                };
                                            if options["header"]["show_status"] == true {
                                                title.push_str(
                                                    if ctx.model.cancelled_tools.contains(call) {
                                                        " · cancelled"
                                                    } else if *is_error {
                                                        " · error"
                                                    } else {
                                                        " · done"
                                                    },
                                                );
                                            }
                                            if options["header"]["show_duration"] == true {
                                                if let Some(ms) = ctx.model.tool_durations.get(call)
                                                {
                                                    title.push_str(&format!(" · {ms} ms"));
                                                }
                                            }
                                            let style = theme
                                                .resolve_style(
                                                    &options["header"]["style"],
                                                    theme.tool_name,
                                                )
                                                .unwrap_or(theme.tool_name);
                                            rows.push(Line::styled(title, style));
                                        }
                                        if options["arguments"]["visible"] == true {
                                            if let Some(args) = tool_args.get(call) {
                                                let style = theme
                                                    .resolve_style(
                                                        &options["arguments"]["style"],
                                                        theme.dim,
                                                    )
                                                    .unwrap_or(theme.dim);
                                                rows.extend(visual_rows(
                                                    Line::styled(
                                                        sanitize(&args.to_string()),
                                                        style,
                                                    ),
                                                    usize::from(panel_inner_width(&options, width)),
                                                    options["arguments"]["wrap"] != false,
                                                ));
                                            }
                                        }
                                        if options["output"]["visible"] != false {
                                            let style = theme
                                                .resolve_style(
                                                    &options["output"]["style"],
                                                    inherited,
                                                )
                                                .unwrap_or(inherited);
                                            rows.extend(
                                                output
                                                    .lines()
                                                    .take(limit.saturating_add(1))
                                                    .map(|s| Line::styled(sanitize(s), style)),
                                            );
                                        }
                                        rows
                                    };
                                    let inner = usize::from(panel_inner_width(&options, width));
                                    let mut laid_out = Vec::new();
                                    for (index, row) in body.into_iter().enumerate() {
                                        let remaining =
                                            limit.saturating_add(1).saturating_sub(laid_out.len());
                                        if remaining == 0 {
                                            break;
                                        }
                                        laid_out.extend(visual_rows_limited(
                                            row,
                                            inner,
                                            index < header_rows
                                                || options["output"]["wrap"] != false,
                                            remaining,
                                        ));
                                    }
                                    body = laid_out;
                                    if body.len() > limit {
                                        body.truncate(limit);
                                        if limit > 1 {
                                            body.push(Line::styled("… more lines", theme.dim));
                                        }
                                    }
                                    lines.extend(panel(body, &options, width, theme, inherited));
                                    for _ in 0..options["spacing"].as_u64().unwrap_or(0).min(64) {
                                        lines.push(Line::styled(
                                            " ".repeat(width.into()),
                                            background,
                                        ));
                                    }
                                    return;
                                }
                                // Lua card (host-published) shadows the built-in.
                                // The card owns its lines verbatim — no forced
                                // indent, no header; plugins format everything.
                                if let Some(card) = self.cards.get(call) {
                                    for row in card.iter().cloned() {
                                        lines.extend(card_rows(row, width, theme));
                                    }
                                    return;
                                }
                                let style = if *is_error {
                                    theme.error
                                } else {
                                    theme.tool_output
                                };
                                let total = output.lines().count();
                                for l in output.lines().take(TOOL_CARD_MAX_LINES) {
                                    lines.push(Line::styled(format!("  │ {}", sanitize(l)), style));
                                }
                                if total > TOOL_CARD_MAX_LINES {
                                    lines.push(Line::styled(
                                        format!(
                                            "  │ … {} more lines ({})",
                                            total - TOOL_CARD_MAX_LINES,
                                            sanitize(name)
                                        ),
                                        theme.dim,
                                    ));
                                }
                            }
                            Entry::Compaction { summary, shadowed } => {
                                lines.push(Line::default());
                                lines.push(Line::styled(
                                    format!(
                                        "── {shadowed} earlier events compacted into a summary ──"
                                    ),
                                    theme.dim,
                                ));
                                lines.push(Line::default());
                                lines.extend(render_markdown(summary, width, theme));
                            }
                            Entry::Notice(text) => {
                                for line in text.lines() {
                                    for wrapped in
                                        textwrap::wrap(&sanitize(line), usize::from(width.max(1)))
                                    {
                                        lines.push(Line::styled(wrapped.into_owned(), theme.dim));
                                    }
                                }
                            }
                        }
                    })();
                    let cached = (fingerprint, state, std::mem::take(&mut lines));
                    if entry_index < self.entry_cache.len() {
                        self.entry_cache[entry_index] = cached;
                    } else {
                        self.entry_cache.push(cached);
                    }
                }
                let bytes = row_bytes(&self.entry_cache[entry_index].2);
                self.retained_bytes -= self.resident_bytes.remove(&entry_index).unwrap_or(0);
                if bytes != 0 {
                    self.resident_bytes.insert(entry_index, bytes);
                }
                self.retained_bytes += bytes;
                durable_rows += self.entry_cache[entry_index].2.len();
                if in_place {
                    let delta = scroll_delta(self.entry_cache[entry_index].2.len(), old_height);
                    if delta != 0 {
                        pending.push((entry_index, delta));
                        pending_sum = pending_sum.saturating_add(delta);
                    }
                } else {
                    self.row_ends.push(durable_rows);
                }
            }
            if !pending.is_empty() {
                shift_rows(
                    &mut self.row_ends,
                    &mut self.card_rows,
                    &self.cached_calls,
                    &pending,
                    &laid,
                );
                #[cfg(test)]
                {
                    self.row_shift_passes += 1;
                }
            }
            durable_rows = self.row_ends.last().copied().unwrap_or(0);
            if !progressive.is_empty() {
                // Offer next frame what fits the budget at this frame's rate.
                let elapsed = refill_started.elapsed().as_nanos().max(1);
                self.refill_batch = if background_skipped > 0 {
                    background_laid
                } else {
                    (background_laid as u128 * budget.as_nanos() / elapsed).min(MAX_REFILL as u128)
                        as usize
                }
                .clamp(MIN_REFILL, MAX_REFILL);
            }
            self.cache_card_revision = card_revision;
            self.cache_history_revision = ctx.model.history_revision;
            self.cache_interaction = interaction;
            self.cache_focused_call = self.focused_call.clone();
            self.cache_expanded = self.expanded.clone();
            self.cache_focused_thinking = self.focused_thinking;
            self.cache_thinking_expanded = self.thinking_expanded.clone();
            self.cache_epoch = ctx.model.history_epoch;
            self.cache_view = view;
            self.cache_show_hidden = self.show_hidden;
            self.durable_stamp = Some(stamp);
        }
        lines.clear();

        // Live stream below the durable entries.
        if let Some(live) = &ctx.model.live {
            lines.push(Line::default());
            if !live.thinking.is_empty() && self.config["thinking"]["visible"] != false {
                if configured {
                    let mut options = merge_options(
                        &serde_json::json!({"label":{"text":"Thinking"},"style":"thinking"}),
                        &self.config["thinking"],
                    );
                    let key = (
                        ctx.model
                            .live_assistant_id
                            .unwrap_or(ctx.model.next_assistant_id.max(assistant_count)),
                        0,
                    );
                    if self.focused_thinking == Some(key) {
                        options["marker"] =
                            serde_json::json!({"text":">","mode":"first_line","style":"title"});
                    }
                    let expanded = self
                        .thinking_expanded
                        .get(&key)
                        .copied()
                        .unwrap_or(options["display"] == "expanded");
                    let limit = if expanded {
                        usize::MAX
                    } else if options["display"] == "collapsed" {
                        0
                    } else {
                        options["preview_lines"].as_u64().unwrap_or(3) as usize
                    };
                    let inner = panel_inner_width(&options, width);
                    let rows = live
                        .thinking
                        .lines()
                        .flat_map(|s| {
                            visual_rows_limited(
                                Line::raw(sanitize(s)),
                                usize::from(inner),
                                true,
                                limit,
                            )
                        })
                        .take(limit)
                        .collect();
                    lines.extend(panel(rows, &options, width, theme, background));
                } else if let Some(l) = live.thinking.lines().last() {
                    lines.push(Line::styled(format!("· {}", sanitize(l)), theme.thinking));
                }
            }
            if !live.text.is_empty() {
                let options = merge_options(&self.config["message"], &self.config["assistant"]);
                let body = crate::core::render::render_markdown_configured(
                    &live.text,
                    if configured {
                        panel_inner_width(&options, width)
                    } else {
                        width
                    },
                    theme,
                    &options["markdown"],
                );
                if configured {
                    if options["visible"] != false {
                        lines.extend(panel(
                            message_rows(body, &options, width),
                            &options,
                            width,
                            theme,
                            background.patch(theme.assistant_text),
                        ));
                    }
                } else {
                    lines.extend(body);
                }
            }
            for (call, name) in &live.running_tools {
                self.card_rows
                    .insert(call.clone(), durable_rows + lines.len());
                if configured {
                    let options = merge_options(&self.config["tool"], &self.config["tools"][name]);
                    let mut options = merge_options(&options, &options["states"]["running"]);
                    if options["visible"] == false {
                        continue;
                    }
                    if let Some(expanded) = self.expanded.get(call) {
                        options["display"] =
                            serde_json::json!(if *expanded { "expanded" } else { "collapsed" });
                    }
                    if let Some(card) = self.cards.get(call) {
                        let inner = panel_inner_width(&options, width);
                        let limit = match options["display"].as_str() {
                            Some("expanded") => usize::MAX,
                            Some("collapsed") => 1,
                            _ => options["preview_lines"].as_u64().unwrap_or(8) as usize + 1,
                        };
                        let body = card
                            .iter()
                            .take(limit)
                            .flat_map(|row| card_rows(row.clone(), inner, theme))
                            .collect();
                        lines.extend(panel(body, &options, width, theme, background));
                        continue;
                    }
                    if options["header"]["visible"] != false {
                        let mut title = if options["header"]["show_name"] == false {
                            String::new()
                        } else {
                            sanitize(name)
                        };
                        if options["header"]["show_status"] == true {
                            title.push_str(" · running");
                        }
                        let style = theme
                            .resolve_style(&options["header"]["style"], theme.tool_name)
                            .unwrap_or(theme.tool_name);
                        lines.extend(panel(
                            vec![Line::styled(title, style)],
                            &options,
                            width,
                            theme,
                            background,
                        ));
                    }
                } else {
                    lines.push(Line::styled(
                        format!("{}…", sanitize(name)),
                        theme.tool_name,
                    ));
                }
            }
        }

        // Input accepted while busy, not committed yet: below everything,
        // since that is where it will land, labelled with its delivery.
        for pending in &ctx.model.pending {
            let state = match pending.intent {
                UserIntent::Steer => "steer · next step",
                _ => "queued · after this turn",
            };
            let mut body: Vec<Line<'static>> = Vec::new();
            for part in &pending.content {
                match part {
                    ContentPart::Text { text } => {
                        body.extend(text.lines().map(|s| Line::raw(sanitize(s))))
                    }
                    ContentPart::Image { attachment } => body.push(Line::raw(format!(
                        "[Image · {} × {} · {} bytes]",
                        attachment.width, attachment.height, attachment.bytes
                    ))),
                    _ => {}
                }
            }
            if configured {
                let defaults = serde_json::json!({"marker":{"text":">","mode":"first_line","style":"user_prefix"}});
                let mut options = merge_options(
                    &merge_options(&defaults, &self.config["message"]),
                    &self.config["user"],
                );
                let label = options["label"]["text"]
                    .as_str()
                    .unwrap_or("You")
                    .to_owned();
                options["label"] =
                    serde_json::json!({"text": format!("{label} ({state})"), "style": "dim"});
                lines.push(Line::default());
                lines.extend(panel(
                    message_rows(body, &options, width),
                    &options,
                    width,
                    theme,
                    background.patch(theme.dim),
                ));
            } else {
                lines.push(Line::default());
                lines.push(Line::styled(format!("({state})"), theme.dim));
                for (i, line) in body.into_iter().enumerate() {
                    let mut spans = vec![Span::styled(
                        if i == 0 { "> " } else { "  " }.to_string(),
                        theme.dim,
                    )];
                    spans.extend(line.spans);
                    lines.push(Line::from(spans).style(theme.dim));
                }
            }
        }

        self.total_rows = durable_rows + lines.len();
        self.viewport_height = usize::from(area.height);
        let height = self.viewport_height;
        let offset = ctx
            .model
            .scroll_from_bottom
            .min(self.total_rows.saturating_sub(height));
        // Without an anchor the effective offset is `offset`; an anchor
        // moves `start` by the scroll delta instead (see below).
        let mut effective_scroll = offset;
        let mut end = self.total_rows - offset;
        let mut start = end.saturating_sub(height);
        if ctx.model.scroll_from_bottom != 0 && self.last_scroll != 0 {
            if let Some((id, row)) = &self.scroll_anchor {
                if let Some(&index) = self.cached_positions.get(id) {
                    let base = if index == 0 {
                        0
                    } else {
                        self.row_ends[index - 1]
                    };
                    let anchored = base + row.min(&(self.row_ends[index] - base).saturating_sub(1));
                    let delta = scroll_delta(self.last_scroll, ctx.model.scroll_from_bottom);
                    effective_scroll = ctx.model.scroll_from_bottom;
                    start = anchored
                        .saturating_add_signed(delta)
                        .min(self.total_rows.saturating_sub(height));
                    end = (start + height).min(self.total_rows);
                }
            }
            if let Some((identity, row)) = self.live_scroll_anchor {
                let base = if ctx.model.live.is_some() && identity == ctx.model.live_assistant_id {
                    Some(durable_rows)
                } else {
                    identity
                        .and_then(|id| {
                            ctx.model
                                .assistant_ids
                                .iter()
                                .find_map(|(index, value)| (*value == id).then_some(*index))
                        })
                        .map(|index| {
                            if index == 0 {
                                0
                            } else {
                                self.row_ends[index - 1]
                            }
                        })
                };
                if let Some(base) = base {
                    let delta = scroll_delta(self.last_scroll, ctx.model.scroll_from_bottom);
                    effective_scroll = ctx.model.scroll_from_bottom;
                    start = (base + row)
                        .saturating_add_signed(delta)
                        .min(self.total_rows.saturating_sub(height));
                    end = (start + height).min(self.total_rows);
                }
            }
        }
        // Scrolling up can move the view by at most `start` more rows. While
        // rows above are estimates (`stale`), progressive refill can grow
        // them before the next frame, so a clamp from this frame could stop
        // short of the real top: leave scroll-up unclamped until exact.
        ctx.model.scroll_extent.set(if self.stale.is_empty() {
            effective_scroll.saturating_add(start)
        } else {
            usize::MAX
        });
        let selected_index = self
            .selected_message
            .as_ref()
            .and_then(|id| ctx.model.entry_ids.iter().position(|target| target == id));
        if let Some(index) = selected_index.filter(|index| *index < self.row_ends.len()) {
            let base = index.checked_sub(1).map_or(0, |i| self.row_ends[i]);
            let selected_end = self.row_ends[index];
            let scroll = self
                .message_scroll
                .min(selected_end.saturating_sub(base).saturating_sub(1));
            start = if selected_end.saturating_sub(base) > height || scroll > 0 {
                base + scroll
            } else {
                selected_end
                    .saturating_sub(height.saturating_sub(2))
                    .min(base)
            }
            .min(self.total_rows.saturating_sub(height));
            end = (start + height).min(self.total_rows);
        }
        self.live_scroll_anchor = if ctx.model.scroll_from_bottom != 0
            && start >= durable_rows
            && ctx.model.live.is_some()
        {
            Some((ctx.model.live_assistant_id, start - durable_rows))
        } else {
            None
        };
        self.last_scroll = ctx.model.scroll_from_bottom;
        let mut visible = Vec::with_capacity(height);
        let mut selected_rows = Vec::new();
        let first = self.row_ends.partition_point(|end| *end <= start);
        self.scroll_anchor = if ctx.model.scroll_from_bottom != 0 {
            self.cached_ids.get(first).map(|id| {
                (
                    id.clone(),
                    start.saturating_sub(if first == 0 {
                        0
                    } else {
                        self.row_ends[first - 1]
                    }),
                )
            })
        } else {
            None
        };
        let last = self
            .row_ends
            .partition_point(|row| *row < end)
            .saturating_add(1)
            .min(self.entry_cache.len());
        self.refill = (first..last).filter(|i| self.evicted.contains(i)).collect();
        if !self.refill.is_empty() {
            self.render(ctx, self.last_area, buf);
            return;
        }
        for index in first..self.entry_cache.len() {
            let base = if index == 0 {
                0
            } else {
                self.row_ends[index - 1]
            };
            if base >= end {
                break;
            }
            let rows = &self.entry_cache[index].2;
            for (row_index, row) in rows
                .iter()
                .enumerate()
                .take(end.saturating_sub(base).min(rows.len()))
                .skip(start.saturating_sub(base).min(rows.len()))
            {
                let mut row = row.clone();
                if selected_index == Some(index) {
                    let fallback = ratatui::style::Style::default()
                        .bg(ratatui::style::Color::Rgb(0x45, 0x40, 0x3a));
                    row = row.patch_style(
                        theme
                            .resolve_style(&self.config["selection"]["style"], fallback)
                            .unwrap_or(fallback),
                    );
                    if !self.message_expanded
                        && row_index >= 3
                        && !matches!(ctx.model.entries[index], Entry::ToolResult { .. })
                    {
                        continue;
                    }
                    selected_rows.push(visible.len());
                }
                visible.push(row);
            }
        }
        if end > durable_rows {
            visible.extend(
                lines[start.saturating_sub(durable_rows)..end - durable_rows]
                    .iter()
                    .cloned(),
            );
        }
        render_bottom_anchored(&visible, 0, area, buf);
        if gutter > 0 {
            let style = theme
                .resolve_style(
                    &self.config["selection"]["marker"]["style"],
                    theme.tool_name,
                )
                .unwrap_or(theme.tool_name);
            let top = area.y + area.height.saturating_sub(visible.len() as u16);
            for row in selected_rows {
                buf.set_stringn(
                    marker_x,
                    top + row as u16,
                    marker,
                    usize::from(gutter.saturating_sub(1)),
                    style,
                );
            }
        }
        let budget = self.config["cache_bytes"]
            .as_u64()
            .unwrap_or(8 * 1024 * 1024) as usize;
        if self.retained_bytes > budget {
            let mut candidates: Vec<_> = self.resident_bytes.keys().copied().collect();
            candidates.sort_unstable_by_key(|i| {
                std::cmp::Reverse(if *i < first {
                    first - *i
                } else {
                    i.saturating_sub(last.saturating_sub(1))
                })
            });
            for index in candidates {
                if self.retained_bytes <= budget {
                    break;
                }
                self.retained_bytes -= self.resident_bytes.remove(&index).unwrap_or(0);
                self.entry_cache[index].2 = Vec::new();
                self.evicted.insert(index);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[test]
    fn inspect_agent_from_focused_or_selected_tool() {
        use super::*;
        use crate::{
            app::{Action, Model},
            theme::Theme,
        };
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = Model::new("root".into(), String::new());
        model.entries.push(Entry::Assistant {
            model: "m".into(),
            content: vec![ContentPart::ToolUse {
                call: "call".into(),
                name: "send_message".into(),
                args: serde_json::json!({"agent_id":"child"}),
            }],
        });
        model.entries.push(Entry::ToolResult {
            call: "call".into(),
            name: "send_message".into(),
            output: "ok".into(),
            is_error: false,
        });
        model.entry_ids = vec!["assistant".into(), "result".into()];
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        for selected in [None, Some("assistant"), Some("result")] {
            let mut chat = Chat::with_cards(CardCache::default());
            chat.focused_call = Some("call".into());
            chat.selected_message = selected.map(str::to_owned);
            let outcome = chat.on_key(&ctx, KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
            assert!(
                matches!(outcome.actions.as_slice(), [Action::Custom(name, payload)]
                if name == "agents:inspect" && payload["call"] == "call" && payload["target"] == "child" && payload["session"] == "root")
            );
        }
    }

    /// Render-only diagnostic: no terminal I/O, event loop, or Lua card publication.
    /// Run alone with --ignored --nocapture (prefer --release for useful timings).
    #[test]
    #[ignore = "diagnostic performance workload; prints timings without timing assertions"]
    fn diagnostic_streaming_resize_performance() {
        use super::*;
        use crate::{
            app::{LiveStep, Model},
            theme::Theme,
        };
        use std::time::{Duration, Instant};

        fn measure(
            chat: &mut Chat,
            model: &mut Model,
            theme: &Theme,
            area: Rect,
            phase: &str,
            samples: usize,
            delta: bool,
        ) {
            let mut buffer = Buffer::empty(area);
            let visits = chat.entry_visits;
            let mut times = Vec::new();
            for i in 0..samples {
                if delta {
                    model.live.as_mut().unwrap().text.push_str(&format!(
                        "\n\nStream delta {i}: another **result** with `inline code`.\n"
                    ));
                }
                buffer.reset();
                let start = Instant::now();
                chat.render(&Ctx { model, theme }, area, &mut buffer);
                times.push(start.elapsed());
                std::hint::black_box(&buffer);
            }
            let total: Duration = times.iter().sum();
            times.sort();
            eprintln!(
                "  {phase:24} {w}x{h} n={samples} median={:.3}ms max={:.3}ms total={:.3}ms entry_visits={} builds=n/a retained={}KiB evicted={}",
                times[times.len() / 2].as_secs_f64() * 1000.0,
                times.last().unwrap().as_secs_f64() * 1000.0,
                total.as_secs_f64() * 1000.0,
                chat.entry_visits - visits,
                chat.retained_bytes / 1024,
                chat.evicted.len(),
                w = area.width,
                h = area.height,
            );
        }

        // Unique sources prevent identical fixture entries from turning rebuilds
        // into unrealistic Markdown-cache hits. Include many fenced Rust snippets.
        fn markdown(label: &str, sections: usize) -> String {
            (0..sections).map(|i| format!(
                "## {label}: section {i}\n\n{}\n\n```rust\nfn inspect_{i}(values: &[usize]) -> usize {{\n    values.iter().filter(|value| **value > {i}).sum()\n}}\n```\n\n- Check **results** and `cache_width` before continuing.\n\n",
                "Long streamed analysis with Unicode café 漢字, **emphasis**, and `inline code`; inspect the tool output and preserve unrelated work. ".repeat(6),
            )).collect()
        }

        let theme = Theme::default();
        // Separate one-time lazy syntect initialization from history scaling.
        let start = Instant::now();
        std::hint::black_box(crate::core::highlight::highlight_code(
            "fn warmup() {}",
            "rust",
        ));
        eprintln!(
            "syntax initialization: {:.3}ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
        eprintln!("entry_visits is a per-phase delta; no build counter exists in this checkout.");
        eprintln!(
            "Theme::default, flavor-like structured 100-line code cards (no Lua execution), default cache budget; render time excludes fixture creation, buffer reset, and delta append."
        );
        for count in [100, 500] {
            for display in ["preview", "collapsed"] {
                let mut model = Model::new(format!("perf-{count}-{display}"), "fake".into());
                model.history_epoch = 1;
                model.history_revision = 1;
                let mut payload_bytes = 0;
                // Each group is an assistant with four calls and their four results.
                for group in 0..count / 5 {
                    let text = markdown(&format!("{count}-{display}-assistant-{group}"), 12);
                    let thinking = markdown(&format!("{count}-{display}-thinking-{group}"), 8);
                    payload_bytes += text.len() + thinking.len();
                    let mut content = vec![
                        ContentPart::Thinking {
                            text: thinking,
                            signature: None,
                        },
                        ContentPart::Text { text },
                    ];
                    for tool in 0..4 {
                        content.push(ContentPart::ToolUse {
                            call: format!("call-{group}-{tool}"), name: "Read".into(),
                            args: serde_json::json!({"path":format!("src/module_{group}_{tool}.rs")}),
                        });
                    }
                    model.assistant_ids.insert(model.entries.len(), group);
                    model.entries.push(Entry::Assistant {
                        model: "fake".into(),
                        content,
                    });
                    for tool in 0..4 {
                        let output =
                            markdown(&format!("{count}-{display}-output-{group}-{tool}"), 24);
                        payload_bytes += output.len();
                        model.entries.push(Entry::ToolResult {
                            call: format!("call-{group}-{tool}"),
                            name: "Read".into(),
                            output,
                            is_error: false,
                        });
                    }
                }
                model.entry_ids = (0..count).map(|i| format!("event-{i}")).collect();
                model.next_assistant_id = count / 5;
                // Match relevant flavors/default/lua/theme.lua layout and preview
                // defaults; also test both thinking and tools fully collapsed.
                let mut chat = Chat {
                    config: serde_json::json!({
                        "assistant": {"style":"assistant_text", "marker":false},
                        "thinking": {"display":display, "preview_lines":3, "style":"thinking"},
                        "tool": {
                            "border":{"kind":"rounded"},
                            "padding":{"left":1,"right":1},
                            "display":display, "preview_lines":8,
                            "header":{"show_name":true,"show_status":true,"show_duration":true},
                            "states":{"error":{"display":"expanded","style":"error"}}
                        }
                    }),
                    ..Default::default()
                };
                // Simulate host-published structured Read cards: highlighting
                // receives the whole 100-line block even with an 8-row preview.
                for group in 0..count / 5 {
                    for tool in 0..4 {
                        let source: String = (0..100)
                            .map(|line| {
                                format!(
                            "let value_{line} = inspect(&items[{group}..{tool}]); // source line\n"
                        )
                            })
                            .collect();
                        chat.cards.insert(
                            format!("call-{group}-{tool}"),
                            vec![
                                crate::modules::tool_cards::CardLine {
                                    text: "Read · done".into(),
                                    structured: true,
                                    is_header: true,
                                    ..Default::default()
                                },
                                crate::modules::tool_cards::CardLine {
                                    structured: true,
                                    block: Some(serde_json::json!({
                                        "kind":"code", "text":source, "language":"rust",
                                        "syntax_highlight":true, "line_numbers":true
                                    })),
                                    ..Default::default()
                                },
                            ],
                        );
                    }
                }
                let wide = Rect::new(0, 0, 169, 46);
                let narrow = Rect::new(0, 0, 86, 32);
                eprintln!(
                    "\nhistory={count} tools={} display={display} payload={}KiB",
                    count / 5 * 4,
                    payload_bytes / 1024
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    wide,
                    "initial-idle",
                    1,
                    false,
                );
                measure(&mut chat, &mut model, &theme, wide, "warm-idle", 5, false);
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    narrow,
                    "resized-idle",
                    1,
                    false,
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    narrow,
                    "warm-resized-idle",
                    5,
                    false,
                );

                model.live_assistant_id = Some(count / 5);
                model.live = Some(LiveStep {
                    text: markdown(&format!("{count}-{display}-live"), 24),
                    thinking: markdown("live-thinking", 12),
                    running_tools: vec![("running-current".into(), "Read".into())],
                    ..Default::default()
                });
                eprintln!(
                    "  live text={}KiB thinking={}KiB running_tools=1",
                    model.live.as_ref().unwrap().text.len() / 1024,
                    model.live.as_ref().unwrap().thinking.len() / 1024
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    narrow,
                    "initial-live",
                    1,
                    false,
                );
                measure(&mut chat, &mut model, &theme, narrow, "warm-live", 5, false);
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    wide,
                    "resized-live",
                    1,
                    false,
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    wide,
                    "warm-resized-live",
                    5,
                    false,
                );
                measure(&mut chat, &mut model, &theme, wide, "live-delta", 5, true);

                // Ablation: leave thinking and running cards intact, omit only
                // live Markdown. No history revision change or durable rebuild.
                let text = std::mem::take(&mut model.live.as_mut().unwrap().text);
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    wide,
                    "live-without-text",
                    5,
                    false,
                );
                model.live.as_mut().unwrap().text = text;
                // Isolate Markdown from panel/viewport work. First call is warm
                // after live-delta; each appended byte then forces a source miss.
                for delta in [false, true] {
                    let mut times = Vec::new();
                    for _ in 0..5 {
                        let live = model.live.as_mut().unwrap();
                        if delta {
                            live.text.push('x');
                        }
                        let start = Instant::now();
                        let rows = crate::core::render::render_markdown_configured(
                            &live.text,
                            wide.width,
                            &theme,
                            &serde_json::Value::Null,
                        );
                        std::hint::black_box(&rows);
                        drop(rows);
                        times.push(start.elapsed());
                    }
                    times.sort();
                    eprintln!(
                        "  markdown-only delta={delta} n=5 median={:.3}ms max={:.3}ms builds=n/a",
                        times[2].as_secs_f64() * 1000.0,
                        times[4].as_secs_f64() * 1000.0
                    );
                }

                // Commit the stream, then compare truly idle redraws/resizes.
                let live = model.live.take().unwrap();
                model.live_assistant_id = None;
                model.assistant_ids.insert(model.entries.len(), count / 5);
                model.next_assistant_id += 1;
                model.entries.push(Entry::Assistant {
                    model: "fake".into(),
                    content: vec![
                        ContentPart::Thinking {
                            text: live.thinking,
                            signature: None,
                        },
                        ContentPart::Text { text: live.text },
                    ],
                });
                model.entry_ids.push("committed-live".into());
                model.history_revision += 1;
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    wide,
                    "commit-to-idle",
                    1,
                    false,
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    wide,
                    "post-stream-warm-idle",
                    5,
                    false,
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    narrow,
                    "post-stream-resized-idle",
                    1,
                    false,
                );
                measure(
                    &mut chat,
                    &mut model,
                    &theme,
                    narrow,
                    "post-resize-warm-idle",
                    5,
                    false,
                );
            }
        }
    }

    /// Resize cost on a real session log. Run with
    /// RNESS_PERF_LOG=~/.rness/sessions/<id>/session.v1.jsonl \
    ///   cargo test --release -p rness-tui diagnostic_real_session -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic; needs RNESS_PERF_LOG"]
    fn diagnostic_real_session_resize() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use std::time::Instant;
        let Ok(path) = std::env::var("RNESS_PERF_LOG") else {
            eprintln!("RNESS_PERF_LOG unset");
            return;
        };
        let text = std::fs::read_to_string(&path).unwrap();
        let envelopes: Vec<rness_protocol::events::Envelope> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let session = match &envelopes[0].event {
            rness_protocol::events::SessionEvent::Header(h) => h.session.clone(),
            _ => panic!("no header"),
        };
        let mut model = Model::new(session.clone(), "m".into());
        let start = Instant::now();
        model.load_history(&rness_protocol::api::History::new(session, envelopes));
        eprintln!(
            "project: {} entries in {:.1}ms",
            model.entries.len(),
            start.elapsed().as_secs_f64() * 1000.0
        );
        let theme = Theme::default();
        let mut chat = Chat {
            config: serde_json::json!({
                "assistant": {"style":"assistant_text", "marker":false},
                "thinking": {"display":"collapsed", "style":"thinking"},
                "tool": {"border":{"kind":"rounded"}, "padding":{"left":1,"right":1},
                         "display":"collapsed", "preview_lines":8}
            }),
            ..Default::default()
        };
        if std::env::var("RNESS_PERF_CARDS").is_ok() {
            // Approximate the default flavor's structured cards: a header
            // plus the tool output as a highlighted code block.
            for entry in &model.entries {
                if let Entry::ToolResult { call, output, .. } = entry {
                    chat.cards.insert(
                        call.clone(),
                        vec![
                            crate::modules::tool_cards::CardLine {
                                text: "Tool · done".into(),
                                structured: true,
                                is_header: true,
                                ..Default::default()
                            },
                            crate::modules::tool_cards::CardLine {
                                structured: true,
                                block: Some(serde_json::json!({
                                    "kind":"code", "text":output, "language":"rust",
                                    "syntax_highlight":true, "line_numbers":true
                                })),
                                ..Default::default()
                            },
                        ],
                    );
                }
            }
        }
        for (label, w, h) in [
            ("initial", 169, 46),
            ("warm", 169, 46),
            ("shrink", 86, 46),
            ("grow-back", 169, 46),
            ("grow-new", 200, 46),
        ]
        .into_iter()
        .chain(
            (0..std::env::var("RNESS_PERF_LOOPS")
                .ok()
                .and_then(|n| n.parse::<u16>().ok())
                .unwrap_or(0))
                .map(|i| ("loop", 100 + i % 50, 46)),
        ) {
            let area = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(area);
            let start = Instant::now();
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            eprintln!(
                "  {label:10} {w}x{h} {:.1}ms visits={}",
                start.elapsed().as_secs_f64() * 1000.0,
                chat.entry_visits
            );
        }
    }

    #[test]
    fn subagent_settle_notices_use_agent_then_job_style() {
        use super::*;
        use rness_protocol::events::MessageSource;
        let settle = MessageSource::JobCompletion {
            id: "settle:01CHILD:2".into(),
        };
        let job = MessageSource::JobCompletion { id: "j1".into() };
        assert_eq!(source_key(&settle), "agent");
        assert_eq!(source_key(&job), "job");
        let base = serde_json::json!({
            "label": {"text": "You", "style": "user_prefix"},
            "sources": {"job": {"display": "preview", "label": {"text": "Job", "style": "tool_name"}}}
        });
        // No `agent` options: a settle notice looks like a job card, not "You".
        let options = source_options(&base, Some(&settle));
        assert_eq!(options["label"]["text"], "Job");
        assert_eq!(options["display"], "preview");
        // `agent` layers over `job`.
        let mut themed = base.clone();
        themed["sources"]["agent"] = serde_json::json!({"label": {"text": "Agent"}});
        let options = source_options(&themed, Some(&settle));
        assert_eq!(options["label"]["text"], "Agent");
        assert_eq!(options["label"]["style"], "tool_name");
        assert_eq!(options["display"], "preview");
        assert_eq!(source_options(&themed, Some(&job))["label"]["text"], "Job");
    }

    #[test]
    fn hidden_sources_skip_render_and_selection_until_toggled() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use rness_protocol::events::MessageSource;
        let text = |t: &str| vec![ContentPart::Text { text: t.into() }];
        let mut model = Model::new("hidden".into(), "fake".into());
        model.entries = vec![
            Entry::User {
                content: text("typed prompt"),
                source: None,
            },
            Entry::User {
                content: text("CLOCK-SECRET"),
                source: Some(MessageSource::Hook {
                    event: "pre_step".into(),
                    call: None,
                    tag: Some("time".into()),
                }),
            },
            Entry::User {
                content: text("LINT-SHOWN"),
                source: Some(MessageSource::Hook {
                    event: "pre_step".into(),
                    call: None,
                    tag: Some("lint".into()),
                }),
            },
            Entry::User {
                content: text("job finished"),
                source: Some(MessageSource::JobCompletion { id: "j1".into() }),
            },
        ];
        model.entry_ids = vec!["u0".into(), "u1".into(), "u2".into(), "u3".into()];
        model.history_revision = 1;
        model.history_epoch = 1;
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let area = Rect::new(0, 0, 80, 30);
        let mut chat = Chat {
            config: serde_json::json!({
                "user": {
                    "label": {"text": "You"},
                    "sources": {
                        "hook": {"visible": false, "tags": {"lint": {"visible": true, "label": {"text": "Lint"}}}},
                        "job": {"label": {"text": "Job"}}
                    }
                }
            }),
            ..Default::default()
        };
        let screen = |chat: &mut Chat| {
            let mut buffer = Buffer::empty(area);
            chat.render(&ctx, area, &mut buffer);
            buffer
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let shown = screen(&mut chat);
        assert!(!shown.contains("CLOCK-SECRET"), "hook default hidden");
        assert!(
            shown.contains("LINT-SHOWN") && shown.contains("Lint"),
            "tag overrides hook"
        );
        assert!(
            shown.contains("Job") && shown.contains("job finished"),
            "job relabelled"
        );
        assert!(shown.contains("You") && shown.contains("typed prompt"));

        // Selection walks visible entries only.
        chat.on_binding(&ctx, "select_message");
        assert_eq!(chat.selected_message.as_deref(), Some("u3"));
        for _ in 0..5 {
            chat.on_key(
                &ctx,
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char('k'),
                    crossterm::event::KeyModifiers::NONE,
                ),
            );
            assert_ne!(chat.selected_message.as_deref(), Some("u1"));
        }
        assert_eq!(chat.selected_message.as_deref(), Some("u0"));
        chat.selected_message = None;

        // Toggle reveals, toggle again hides (cache must not go stale).
        chat.on_binding(&ctx, "toggle_hidden");
        assert!(screen(&mut chat).contains("CLOCK-SECRET"));
        chat.on_binding(&ctx, "toggle_hidden");
        assert!(!screen(&mut chat).contains("CLOCK-SECRET"));
    }

    #[test]
    fn selected_compaction_toggle_refreshes_without_leaving_selection() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = Model::new("compaction".into(), "fake".into());
        for entry in [
            Entry::Compaction {
                summary: "Preview text\n\nExpanded detail".into(),
                shadowed: 20,
            },
            Entry::ToolResult {
                call: "tool-call".into(),
                name: "Bash".into(),
                output: "Preview text\n\nExpanded detail".into(),
                is_error: false,
            },
        ] {
            model.entries = vec![entry];
            model.entry_ids = vec!["compaction:checkpoint".into()];
            model.history_revision = 1;
            model.history_epoch = 1;
            let theme = Theme::default();
            let ctx = Ctx {
                model: &model,
                theme: &theme,
            };
            let area = Rect::new(0, 0, 100, 20);
            let mut chat = Chat {
                config: serde_json::json!({
                    "tool": {"display": "preview", "preview_lines": 1},
                    "compaction": {"display": "preview", "preview_lines": 1}
                }),
                ..Default::default()
            };
            let mut buffer = Buffer::empty(area);
            chat.render(&ctx, area, &mut buffer);
            chat.on_binding(&ctx, "select_message");
            chat.render(&ctx, area, &mut buffer);
            let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert!(!text.contains("Expanded detail"));
            for expanded in [true, false, true] {
                chat.on_key(&ctx, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                buffer = Buffer::empty(area);
                chat.render(&ctx, area, &mut buffer);
                let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert_eq!(text.contains("Expanded detail"), expanded, "{text}");
                assert!(text.contains("Preview text"), "{text}");
                assert_eq!(
                    chat.selected_message.as_deref(),
                    Some("compaction:checkpoint")
                );
            }
        }
    }

    #[test]
    fn message_selection_survives_redraw_while_subagents_run() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut model = Model::new("selection".into(), "fake".into());
        model.entries = vec![
            Entry::Notice("Earlier conversation".into()),
            Entry::Notice("Starting subagents".into()),
        ];
        model.entry_ids = vec!["earlier".into(), "latest".into()];
        model.busy = true;
        model.live = Some(crate::app::LiveStep {
            running_tools: vec![
                ("child-1".into(), "subagent".into()),
                ("child-2".into(), "subagent".into()),
            ],
            ..Default::default()
        });
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let mut chat = Chat {
            config: serde_json::json!({}),
            ..Default::default()
        };
        let area = Rect::new(0, 0, 100, 20);
        let mut buffer = Buffer::empty(area);
        chat.render(&ctx, area, &mut buffer);
        assert!(
            chat.on_key(&ctx, KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT))
                .handled
        );
        chat.render(&ctx, area, &mut buffer);
        assert!(chat.captures_input());
        assert_eq!(chat.selected_message.as_deref(), Some("latest"));

        for (key, expected) in [(KeyCode::Up, "earlier"), (KeyCode::Down, "latest")] {
            assert!(chat.on_key(&ctx, KeyEvent::from(key)).handled);
            chat.render(&ctx, area, &mut buffer);
            assert!(chat.captures_input());
            assert_eq!(chat.selected_message.as_deref(), Some(expected));
        }
        assert!(chat.on_key(&ctx, KeyEvent::from(KeyCode::Esc)).handled);
        chat.render(&ctx, area, &mut buffer);
        assert!(!chat.captures_input());
    }

    #[test]
    fn subagent_selection_has_no_stop_key_even_with_legacy_config() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use crossterm::event::{KeyCode, KeyEvent};
        let mut model = Model::new("selection".into(), "fake".into());
        model.entries.push(Entry::ToolResult {
            call: "child-call".into(),
            name: "subagent".into(),
            output: "child running".into(),
            is_error: false,
        });
        model.entry_ids = vec!["result".into()];
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let mut chat = Chat {
            session: Some("selection".into()),
            selected_message: Some("result".into()),
            config: serde_json::json!({"keys":{"selection_stop":"x"}}),
            ..Default::default()
        };
        assert!(chat
            .on_key(&ctx, KeyEvent::from(KeyCode::Char('x')))
            .actions
            .is_empty());
        assert!(!SELECTION_KEYS
            .iter()
            .any(|(name, _, _)| *name == "selection_stop"));
        chat.on_key(&ctx, KeyEvent::from(KeyCode::Enter));
        assert_eq!(chat.expanded.get("child-call"), Some(&true));
    }

    #[test]
    fn inline_selection_preserves_cards_and_surrounding_messages() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("inline".into(), "fake".into());
        model
            .entries
            .push(Entry::Notice("Earlier conversation".into()));
        model.entries.push(Entry::ToolResult {
            call: "tasks".into(),
            name: "TaskWrite".into(),
            output: "{\"tasks\":[]}".into(),
            is_error: false,
        });
        model.entry_ids = vec!["earlier".into(), "task-result".into()];
        let theme = Theme::default();
        let mut chat = Chat {
            config: serde_json::json!({}),
            ..Default::default()
        };
        chat.cards.insert(
            "tasks".into(),
            vec![rness_kernel::presentation::StyledLine {
                text: "Tasks: readable checklist".into(),
                ..Default::default()
            }],
        );
        let area = Rect::new(0, 0, 100, 12);
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let mut buffer = Buffer::empty(area);
        chat.render(&ctx, area, &mut buffer);
        chat.on_binding(&ctx, "select_message");
        chat.render(&ctx, area, &mut buffer);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Earlier conversation"), "{text}");
        assert!(text.contains("Tasks: readable checklist"), "{text}");
        assert!(!text.contains("{\"tasks\""), "{text}");
        assert!(buffer
            .content
            .iter()
            .any(|cell| cell.bg == ratatui::style::Color::Rgb(0x45, 0x40, 0x3a)));
        assert!(!buffer
            .content
            .iter()
            .any(|cell| cell.modifier.contains(ratatui::style::Modifier::REVERSED)));
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        chat.on_key(&ctx, KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        assert_eq!(chat.message_scroll, 0);
        chat.on_key(
            &ctx,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        );
        assert_eq!(chat.message_scroll, 10);
        assert_eq!(chat.selected_message.as_deref(), Some("task-result"));
        chat.on_key(
            &ctx,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert_eq!(chat.message_scroll, 0);
        chat.on_key(
            &ctx,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert_eq!(chat.message_scroll, 0);
        chat.on_key(
            &ctx,
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('k')),
        );
        assert_eq!(chat.selected_message.as_deref(), Some("earlier"));
        chat.config["keys"] =
            serde_json::json!({"selection_scroll_down":"ctrl+f", "selection_copy":false});
        chat.on_key(
            &ctx,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        );
        assert_eq!(chat.message_scroll, 0);
        chat.on_key(
            &ctx,
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        );
        assert_eq!(chat.message_scroll, 10);
        assert!(chat.selection_keys("selection_copy", &["y"]).is_empty());
        let mut remapped = Buffer::empty(area);
        chat.render(&ctx, area, &mut remapped);
        let hint: String = remapped.content.iter().map(|cell| cell.symbol()).collect();
        assert!(hint.contains("ctrl+f scroll down"));
        assert!(!hint.contains("y copy"));
        chat.config["selection"] = serde_json::json!({"style":{"bg":"#504945"},"marker":{"text":">","style":{"fg":"#83a598"}}});
        let mut styled = Buffer::empty(area);
        chat.render(&ctx, area, &mut styled);
        assert!(styled
            .content
            .iter()
            .any(|cell| cell.symbol() == ">"
                && cell.fg == ratatui::style::Color::Rgb(0x83, 0xa5, 0x98)));
        assert!(styled
            .content
            .iter()
            .any(|cell| cell.bg == ratatui::style::Color::Rgb(0x50, 0x49, 0x45)));
        chat.config["selection"]["marker"] = serde_json::json!(false);
        let mut disabled = Buffer::empty(area);
        chat.render(&ctx, area, &mut disabled);
        assert!(!disabled.content.iter().any(|cell| cell.symbol() == ">"));
    }

    #[test]
    fn bounded_rows_match_unbounded_after_eviction_scroll_and_resize() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("bounded".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..150 {
            model.entries.push(Entry::Notice(format!(
                "entry {i}: {}",
                "é 漢字 ".repeat(if i == 70 { 3000 } else { 8 })
            )));
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        for budget in [0, 1024, 8192] {
            // Exact layout: this test is about eviction; lazy estimates drain on
            // a time-adaptive schedule, so row_ends would differ transiently.
            let mut bounded = Chat {
                config: serde_json::json!({"cache_bytes":budget}),
                exact_layout: true,
                ..Default::default()
            };
            let mut reference = Chat {
                config: serde_json::json!({"cache_bytes":1_000_000_000}),
                exact_layout: true,
                ..Default::default()
            };
            for width in [40, 60, 20] {
                for offset in [0, 40, 1000, 50, 0, 400] {
                    model.scroll_from_bottom = offset;
                    let area = Rect::new(0, 0, width, 12);
                    let mut actual = Buffer::empty(area);
                    let mut expected = Buffer::empty(area);
                    bounded.render(
                        &Ctx {
                            model: &model,
                            theme: &theme,
                        },
                        area,
                        &mut actual,
                    );
                    reference.render(
                        &Ctx {
                            model: &model,
                            theme: &theme,
                        },
                        area,
                        &mut expected,
                    );
                    assert_eq!(
                        actual, expected,
                        "budget={budget}, width={width}, offset={offset}"
                    );
                    assert!(
                        bounded
                            .entry_cache
                            .iter()
                            .map(|entry| row_bytes(&entry.2))
                            .sum::<usize>()
                            <= budget
                    );
                    assert_eq!(bounded.row_ends, reference.row_ends);
                }
            }
        }
    }

    #[test]
    fn configured_terminal_states_visibility_and_modes_match_fresh_render() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("matrix".into(), "fake".into());
        model.history_revision = 1;
        model.history_epoch = 1;
        model.entries.push(Entry::ToolResult {
            call: "call".into(),
            name: "Read".into(),
            output: "first\nsecond\nthird".into(),
            is_error: false,
        });
        model.entry_ids.push("event".into());
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        for state in ["success", "error", "cancelled"] {
            if let Entry::ToolResult { is_error, .. } = &mut model.entries[0] {
                *is_error = state != "success";
            }
            model.cancelled_tools.clear();
            if state == "cancelled" {
                model.cancelled_tools.insert("call".into());
            }
            for mode in ["collapsed", "preview", "expanded"] {
                for visible in [false, true] {
                    let config = serde_json::json!({"tool":{"display":mode,"preview_lines":1,"header":{"show_status":true},"states":{state:{"visible":visible,"style":{"bg":"#123456"}}}}});
                    let mut chat = Chat {
                        config,
                        ..Default::default()
                    };
                    let mut buf = Buffer::empty(area);
                    chat.render(
                        &Ctx {
                            model: &model,
                            theme: &theme,
                        },
                        area,
                        &mut buf,
                    );
                    let text: String = buf.content.iter().map(|cell| cell.symbol()).collect();
                    assert_eq!(text.contains("Read"), visible, "{state}/{mode}");
                    assert_eq!(
                        text.contains("first"),
                        visible && mode != "collapsed",
                        "{state}/{mode}"
                    );
                    assert_eq!(
                        text.contains("third"),
                        visible && mode == "expanded",
                        "{state}/{mode}"
                    );
                    if visible {
                        assert!(buf
                            .content
                            .iter()
                            .any(|cell| cell.bg == ratatui::style::Color::Rgb(0x12, 0x34, 0x56)));
                    }
                }
            }
        }
    }

    #[test]
    fn card_publication_visits_only_changed_entry() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("cards".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..1000 {
            model.entries.push(Entry::ToolResult {
                call: format!("call-{i}"),
                name: "Read".into(),
                output: "old".into(),
                is_error: false,
            });
            model.entry_ids.push(format!("event-{i}"));
        }
        let mut chat = Chat {
            exact_layout: true,
            ..Default::default()
        };
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        for text in ["new\nextra\nrows", "short"] {
            let before = chat.entry_visits;
            chat.cards.insert(
                "call-2".into(),
                vec![crate::modules::tool_cards::CardLine {
                    text: text.into(),
                    ..Default::default()
                }],
            );
            buf.reset();
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            assert_eq!(chat.entry_visits, before + 1);
            let mut fresh = Chat {
                cards: chat.cards.clone(),
                exact_layout: true,
                ..Default::default()
            };
            let mut expected = Buffer::empty(area);
            fresh.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut expected,
            );
            assert_eq!(buf, expected);
            assert_eq!(chat.row_ends, fresh.row_ends);
            assert_eq!(chat.card_rows, fresh.card_rows);
        }
        let before = chat.entry_visits;
        chat.focused_call = Some("call-2".into());
        chat.expanded.insert("call-2".into(), true);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_visits, before + 1);
        chat.cards.invalidate();
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let mut fresh = Chat {
            exact_layout: true,
            ..Default::default()
        };
        fresh.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut Buffer::empty(area),
        );
        assert_eq!(chat.row_ends, fresh.row_ends);
    }

    #[test]
    fn appended_history_skips_cached_prefix() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("append".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..1000 {
            model.entries.push(Entry::Notice(format!("entry {i}")));
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut chat = Chat {
            exact_layout: true,
            ..Default::default()
        };
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_visits, 1000);
        model.entries.push(Entry::Notice("new".into()));
        model.entry_ids.push("new-id".into());
        model.history_revision += 1;
        buf.reset();
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_visits, 1001);
        let mut fresh = Chat::default();
        let mut expected = Buffer::empty(area);
        fresh.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut expected,
        );
        assert_eq!(buf, expected);
        model.entries.remove(0);
        model.entry_ids.remove(0);
        model.history_epoch += 1;
        model.history_revision += 1;
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_visits, 2001);
    }

    #[test]
    fn live_scroll_stays_at_same_row_when_stream_grows() {
        use super::*;
        use crate::{
            app::{LiveStep, Model},
            theme::Theme,
        };
        let mut model = Model::new("live".into(), "fake".into());
        model.live_assistant_id = Some(1);
        model.live = Some(LiveStep {
            text: (0..100).map(|i| format!("row {i}\n\n")).collect(),
            ..Default::default()
        });
        model.scroll_from_bottom = 20;
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut chat = Chat::default();
        let mut before = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut before,
        );
        model
            .live
            .as_mut()
            .unwrap()
            .text
            .push_str(&"more text\n\n".repeat(100));
        let mut after = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut after,
        );
        assert_eq!(before, after);
        model.scroll_from_bottom = 0;
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut after,
        );
        assert_ne!(before, after);
    }

    #[test]
    fn pending_input_renders_below_live_step_with_its_delivery() {
        use super::*;
        use crate::app::{LiveStep, Model};
        use crate::theme::Theme;
        let mut model = Model::new("pending".into(), "fake".into());
        model.busy = true;
        model.live = Some(LiveStep {
            text: "working on it".into(),
            ..Default::default()
        });
        model.push_pending(
            UserIntent::Steer,
            vec![ContentPart::Text {
                text: "also check X".into(),
            }],
        );
        model.push_pending(
            UserIntent::Followup,
            vec![ContentPart::Text {
                text: "then Y".into(),
            }],
        );
        let theme = Theme::default();
        let area = Rect::new(0, 0, 60, 20);
        for config in [
            serde_json::json!({}),
            serde_json::json!({"user": {"marker": false, "label": {"text": "You", "style": "user_prefix"}}}),
        ] {
            let mut chat = Chat {
                config,
                ..Default::default()
            };
            let mut buf = Buffer::empty(area);
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            let rows: Vec<String> = (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .collect();
            let find = |needle: &str| {
                rows.iter()
                    .position(|r| r.contains(needle))
                    .unwrap_or_else(|| panic!("{needle:?} missing:\n{}", rows.join("\n")))
            };
            let live = find("working on it");
            let steer = find("steer · next step");
            let queued = find("queued · after this turn");
            assert!(live < steer && steer < find("also check X"));
            assert!(find("also check X") < queued && queued < find("then Y"));
        }
    }

    #[test]
    fn unchanged_revision_skips_durable_rebuild_during_streaming() {
        use super::*;
        use crate::{
            app::{LiveStep, Model},
            theme::Theme,
        };
        let mut model = Model::new("fast".into(), "fake".into());
        model.history_revision = 1;
        model.entries.push(Entry::Notice("durable".into()));
        model.entry_ids.push("event".into());
        let mut chat = Chat::default();
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let ptr = chat.entry_cache[0].2.as_ptr();
        model.live = Some(LiveStep::default());
        for _ in 0..100 {
            model.live.as_mut().unwrap().text.push_str("word ");
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            assert_eq!(ptr, chat.entry_cache[0].2.as_ptr());
        }
        model.entries[0] = Entry::Notice("updated".into());
        model.history_revision += 1;
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_cache[0].0, entry_fingerprint(&model.entries[0]));
    }

    #[test]
    fn scrolled_view_retains_anchor_when_history_grows() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("anchor".into(), "fake".into());
        for i in 0..20 {
            model.entries.push(Entry::Notice(format!("entry {i}")));
            model.entry_ids.push(format!("event-{i}"));
        }
        model.scroll_from_bottom = 10;
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 5);
        let mut chat = Chat::default();
        let mut before = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut before,
        );
        model.entries.push(Entry::Notice("new entry".into()));
        model.entry_ids.push("new-event".into());
        let mut after = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut after,
        );
        assert_eq!(before, after);
        model.scroll_from_bottom = 11;
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut after,
        );
        assert_eq!(chat.scroll_anchor, Some(("event-4".into(), 0)));
        model.scroll_from_bottom = 10;
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut after,
        );
        assert_eq!(before, after);
        model.scroll_from_bottom = 0;
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut after,
        );
        let row = (0..40).map(|x| after[(x, 4)].symbol()).collect::<String>();
        assert!(row.contains("new entry"));
    }

    #[test]
    fn durable_cache_survives_removed_preceding_entry() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("stable".into(), "fake".into());
        model.entries = vec![
            Entry::Notice("first".into()),
            Entry::Notice("retained".into()),
        ];
        model.entry_ids = vec!["event-a".into(), "event-b".into()];
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut chat = Chat::default();
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let retained = chat.entry_cache[1].2.as_ptr();
        model.entries.remove(0);
        model.entry_ids.remove(0);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_cache[0].2.as_ptr(), retained);
        assert_eq!(chat.cached_ids, vec!["event-b"]);
    }

    /// B4-2: offsets beyond 65 535 rows. A tool card at the top, then
    /// ~80k rows of 40-line notices.
    fn tall_transcript() -> crate::app::Model {
        use crate::app::Entry;
        let mut model = crate::app::Model::new("tall".into(), "fake".into());
        model.entries.push(Entry::ToolResult {
            call: "top-call".into(),
            name: "TopTool".into(),
            output: "top output\n".into(),
            is_error: false,
        });
        model.entry_ids.push("e-top".into());
        for i in 0..2000 {
            let body: String = (0..40).map(|l| format!("n{i} l{l}\n")).collect();
            model.entries.push(Entry::Notice(body));
            model.entry_ids.push(format!("e-{i}"));
        }
        model
    }

    fn render_rows(
        chat: &mut super::Chat,
        model: &crate::app::Model,
        area: ratatui::layout::Rect,
    ) -> Vec<String> {
        use super::*;
        let theme = crate::theme::Theme::default();
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn scroll_beyond_u16_rows_reaches_the_top_and_back() {
        use super::*;
        let mut model = tall_transcript();
        let area = Rect::new(0, 0, 60, 20);
        let mut chat = Chat {
            exact_layout: true,
            ..Default::default()
        };
        let bottom = render_rows(&mut chat, &model, area);
        assert!(chat.total_rows > 80_000, "{}", chat.total_rows);
        let extent = chat.total_rows - 20;
        assert_eq!(model.scroll_extent.get(), extent);

        // One jump far past u16::MAX lands exactly where asked.
        model.scroll_up(70_000);
        assert_eq!(model.scroll_from_bottom, 70_000);
        let mid = render_rows(&mut chat, &model, area);
        assert_ne!(mid, bottom);
        model.scroll_down(70_000);
        assert_eq!(render_rows(&mut chat, &model, area), bottom);

        // Saturating scroll clamps to the extent; the top is shown and a
        // single step down moves the view (no dead offset to unwind).
        model.scroll_up(usize::MAX);
        let top = render_rows(&mut chat, &model, area);
        assert!(top[0].contains("top output"), "{top:#?}");
        model.scroll_up(usize::MAX);
        assert_eq!(model.scroll_from_bottom, extent);
        model.scroll_down(1);
        assert_eq!(model.scroll_from_bottom, extent - 1);
        let below = render_rows(&mut chat, &model, area);
        assert_ne!(below, top);
        assert_eq!(below[..19], top[1..]);
    }

    #[test]
    fn card_jump_beyond_u16_rows_targets_the_card() {
        use super::*;
        let mut model = tall_transcript();
        let area = Rect::new(0, 0, 60, 20);
        let theme = crate::theme::Theme::default();
        let mut chat = Chat {
            config: serde_json::json!({}),
            exact_layout: true,
            ..Default::default()
        };
        render_rows(&mut chat, &model, area);
        let actions = chat
            .on_binding(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                "previous_tool",
            )
            .actions;
        let [crate::app::Action::ScrollUp(n)] = actions[..] else {
            panic!("{actions:?}");
        };
        assert!(n > usize::from(u16::MAX), "{n}");
        model.scroll_up(n);
        let rows = render_rows(&mut chat, &model, area);
        assert!(rows[0].contains("top output"), "{rows:#?}");
    }

    #[test]
    fn virtual_viewport_reuses_entries_and_matches_flat_render() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("virtual".into(), "fake".into());
        for i in 0..1000 {
            model.entries.push(Entry::Notice(format!("entry {i}")));
        }
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut chat = Chat {
            exact_layout: true,
            ..Default::default()
        };
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let pointer = chat.entry_cache[0].2.as_ptr();
        for offset in [0, 1, 500, 990, 1000] {
            model.scroll_from_bottom = offset;
            let mut actual = Buffer::empty(area);
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut actual,
            );
            assert_eq!(pointer, chat.entry_cache[0].2.as_ptr());
            let flat: Vec<_> = chat
                .entry_cache
                .iter()
                .flat_map(|entry| entry.2.iter().cloned())
                .collect();
            let mut expected = Buffer::empty(area);
            render_bottom_anchored(&flat, offset, area, &mut expected);
            assert_eq!(actual, expected);
        }
        model.entries[999] = Entry::Notice("changed".into());
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(pointer, chat.entry_cache[0].2.as_ptr());
        assert_eq!(
            chat.entry_cache[999].0,
            entry_fingerprint(&model.entries[999])
        );
        model.entries.truncate(3);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.entry_cache.len(), 3);
        assert_eq!(chat.total_rows, 3);
    }

    #[test]
    fn coalesced_row_shift_matches_per_entry_shifts() {
        use super::*;
        // Pseudo-random heights/deltas; compare against shifting per entry.
        let mut seed = 0x9e37_79b9_u64;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for _ in 0..50 {
            let n = 1 + next(200) as usize;
            let mut end = 0;
            let row_ends: Vec<usize> = (0..n)
                .map(|_| {
                    end += 1 + next(9) as usize;
                    end
                })
                .collect();
            let calls: std::collections::HashMap<String, usize> = (0..n)
                .filter(|_| next(3) == 0)
                .map(|i| (format!("c{i}"), i))
                .collect();
            let card_rows: std::collections::HashMap<String, usize> = calls
                .iter()
                .map(|(call, &i)| (call.clone(), i.checked_sub(1).map_or(0, |p| row_ends[p])))
                .collect();
            let mut changed: Vec<usize> = (0..n).filter(|_| next(4) == 0).collect();
            changed.dedup();
            let pending: Vec<(usize, isize)> = changed
                .iter()
                .map(|&i| (i, next(7) as isize - 3))
                .filter(|(_, d)| *d != 0)
                .collect();
            let (mut naive_ends, mut naive_cards) = (row_ends.clone(), card_rows.clone());
            for &(entry, delta) in &pending {
                for end in &mut naive_ends[entry..] {
                    *end = end.saturating_add_signed(delta);
                }
                for (call, &index) in &calls {
                    if index > entry {
                        let row = naive_cards.get_mut(call).unwrap();
                        *row = row.saturating_add_signed(delta);
                    }
                }
            }
            let (mut ends, mut cards) = (row_ends, card_rows);
            shift_rows(&mut ends, &mut cards, &calls, &pending, &[]);
            assert_eq!(ends, naive_ends);
            assert_eq!(cards, naive_cards);
        }
    }

    #[test]
    fn background_refill_shifts_rows_once_per_frame_and_converges() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("refill".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..3000 {
            if i % 3 == 0 {
                model.entries.push(Entry::ToolResult {
                    call: format!("call-{i}"),
                    name: "Read".into(),
                    output: "line\n".repeat(1 + i % 5),
                    is_error: false,
                });
            } else {
                model
                    .entries
                    .push(Entry::Notice(format!("entry {i} ").repeat(1 + i % 11)));
            }
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        let render = |chat: &mut Chat, model: &Model, area: Rect| {
            let mut buf = Buffer::empty(area);
            chat.render(
                &Ctx {
                    model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            buf
        };
        let wide = Rect::new(0, 0, 100, 12);
        let narrow = Rect::new(0, 0, 33, 12);
        // A zero budget lays out exactly MIN_REFILL of the offered batch
        // and skips the rest, so skipped entries sit below laid-out ones.
        let mut chat = Chat {
            refill_budget: Some(std::time::Duration::ZERO),
            ..Default::default()
        };
        render(&mut chat, &model, wide);
        render(&mut chat, &model, narrow);
        assert!(!chat.stale.is_empty());
        let mut frames = 0;
        while !chat.stale.is_empty() {
            frames += 1;
            assert!(frames < 1000, "refill did not converge");
            let (passes, stale) = (chat.row_shift_passes, chat.stale.len());
            chat.refill_batch = 4 * MIN_REFILL;
            render(&mut chat, &model, narrow);
            assert!(chat.row_shift_passes - passes <= 1);
            assert!(stale - chat.stale.len() <= MIN_REFILL);
            // Card jumps read `card_rows` mid-refill: it must track the
            // (partly estimated) row index every frame.
            for (call, &index) in &chat.cached_calls {
                let start = index.checked_sub(1).map_or(0, |i| chat.row_ends[i]);
                assert_eq!(chat.card_rows.get(call), Some(&start), "{call}");
            }
        }
        let mut reference = Chat {
            exact_layout: true,
            ..Default::default()
        };
        let expected = render(&mut reference, &model, narrow);
        assert_eq!(chat.row_ends, reference.row_ends);
        assert_eq!(chat.card_rows, reference.card_rows);
        assert_eq!(render(&mut chat, &model, narrow), expected);
    }

    /// A Lua card that changes every frame (spinner, live progress) makes
    /// every frame a dirty-card frame. Background refill must still run
    /// after the dirty cards, or `stale` never empties: `scroll_extent`
    /// stays unclamped and estimated `card_rows` stay forever.
    #[test]
    fn background_refill_finishes_while_a_card_changes_every_frame() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("spinner".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..3000 {
            if i % 3 == 0 {
                model.entries.push(Entry::ToolResult {
                    call: format!("call-{i}"),
                    name: "Read".into(),
                    output: "line\n".repeat(1 + i % 5),
                    is_error: false,
                });
            } else {
                model
                    .entries
                    .push(Entry::Notice(format!("entry {i} ").repeat(1 + i % 11)));
            }
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 12);
        // Zero budget: exactly MIN_REFILL background entries per frame.
        let mut chat = Chat {
            refill_budget: Some(std::time::Duration::ZERO),
            ..Default::default()
        };
        let publish = |chat: &Chat, frame: usize| {
            chat.cards.insert(
                "call-2997".into(),
                vec![rness_kernel::presentation::StyledLine {
                    text: format!("spinner {}", ["|", "/", "-", "\\"][frame % 4]),
                    ..Default::default()
                }],
            );
        };
        let render = |chat: &mut Chat| {
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut Buffer::empty(area),
            );
        };
        publish(&chat, 0);
        render(&mut chat);
        let stale = chat.stale.len();
        assert!(stale > 100, "{stale}");
        // N = what the refill needs at MIN_REFILL per frame, plus slack.
        let limit = stale / MIN_REFILL + 10;
        let mut frames = 0;
        while !chat.stale.is_empty() {
            frames += 1;
            assert!(
                frames <= limit,
                "refill stalled: {} stale after {frames} frames",
                chat.stale.len()
            );
            let before = chat.cards.revision();
            publish(&chat, frames);
            assert_ne!(chat.cards.revision(), before);
            render(&mut chat);
            assert_eq!(chat.cache_card_revision, chat.cards.revision());
        }
        assert_ne!(model.scroll_extent.get(), usize::MAX);
        assert_eq!(model.scroll_extent.get(), chat.total_rows - 12);
        let mut reference = Chat {
            exact_layout: true,
            ..Default::default()
        };
        reference.cards.insert(
            "call-2997".into(),
            chat.cards.get(&"call-2997".into()).unwrap().to_vec(),
        );
        render(&mut reference);
        assert_eq!(chat.row_ends, reference.row_ends);
        assert_eq!(chat.card_rows, reference.card_rows);
    }

    #[test]
    fn width_only_resize_lays_out_the_window_and_converges() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("resize".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..3000 {
            if i % 4 == 0 {
                model.entries.push(Entry::ToolResult {
                    call: format!("call-{i}"),
                    name: "Read".into(),
                    output: format!("output {i} ").repeat(1 + i % 13),
                    is_error: false,
                });
            } else {
                model
                    .entries
                    .push(Entry::Notice(format!("entry {i} ").repeat(1 + i % 11)));
            }
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        let render = |chat: &mut Chat, model: &Model, area: Rect| {
            let mut buf = Buffer::empty(area);
            chat.render(
                &Ctx {
                    model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            buf
        };
        let exact = |model: &Model, area: Rect| {
            let mut chat = Chat {
                exact_layout: true,
                ..Default::default()
            };
            let buf = render(&mut chat, model, area);
            (chat, buf)
        };
        let drain = |chat: &mut Chat, model: &Model, area: Rect| {
            for _ in 0..1000 {
                if chat.stale.is_empty() {
                    return;
                }
                render(chat, model, area);
            }
            panic!("refill did not converge");
        };
        let mut chat = Chat::default();
        let wide = Rect::new(0, 0, 100, 12);
        render(&mut chat, &model, wide);
        drain(&mut chat, &model, wide);
        for area in [
            Rect::new(0, 0, 37, 12),
            wide,
            Rect::new(0, 0, 61, 20),
            Rect::new(0, 0, 37, 12),
        ] {
            let before = chat.entry_visits;
            let frame = render(&mut chat, &model, area);
            assert!(chat.entry_visits - before < 100, "{area:?}");
            assert_eq!(frame, exact(&model, area).1, "{area:?}");
            // Card rows follow the rescaled (estimated) row index.
            for (call, &index) in &chat.cached_calls {
                let start = index.checked_sub(1).map_or(0, |i| chat.row_ends[i]);
                assert_eq!(chat.card_rows.get(call), Some(&start), "{call}");
            }
            drain(&mut chat, &model, area);
            let (reference, _) = exact(&model, area);
            assert_eq!(chat.row_ends, reference.row_ends, "{area:?}");
            assert_eq!(chat.card_rows, reference.card_rows, "{area:?}");
        }
        // Resized while scrolled: the jump to the top still shows exact rows.
        model.scroll_from_bottom = 500;
        render(&mut chat, &model, wide);
        render(&mut chat, &model, Rect::new(0, 0, 45, 12));
        model.scroll_from_bottom = usize::MAX;
        let top = render(&mut chat, &model, Rect::new(0, 0, 45, 12));
        assert_eq!(top, exact(&model, Rect::new(0, 0, 45, 12)).1);
        // Resized while scrolled far up: only the window around the scroll
        // anchor is laid out (not everything between it and the bottom), the
        // frame is exact, and refill converging around it does not move it.
        let narrow = Rect::new(0, 0, 45, 12);
        drain(&mut chat, &model, narrow);
        model.scroll_from_bottom = chat.total_rows - 300;
        render(&mut chat, &model, narrow);
        render(&mut chat, &model, narrow);
        let before = chat.entry_visits;
        let resized = render(&mut chat, &model, wide);
        assert!(
            chat.entry_visits - before < 100,
            "{}",
            chat.entry_visits - before
        );
        assert!(
            chat.stale.iter().any(|&index| index > 2000),
            "below-window rows left as estimates"
        );
        drain(&mut chat, &model, wide);
        assert_eq!(render(&mut chat, &model, wide), resized);
        let (reference, _) = exact(&model, wide);
        assert_eq!(chat.row_ends, reference.row_ends);
        assert_eq!(chat.card_rows, reference.card_rows);
    }

    #[test]
    fn scroll_up_is_not_clamped_by_estimated_rows() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("estimates".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        // Long single lines: estimates (len / width + 1) undercount the
        // word-wrapped layout, so an estimated extent is too small.
        for i in 0..2000 {
            model
                .entries
                .push(Entry::Notice(format!("word{i} ").repeat(40)));
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        let area = Rect::new(0, 0, 30, 10);
        let mut chat = Chat::default();
        let mut buf = Buffer::empty(area);
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        chat.render(&ctx, Rect::new(0, 0, 100, 10), &mut buf);
        chat.render(&ctx, area, &mut buf);
        assert!(!chat.stale.is_empty());
        assert_eq!(model.scroll_extent.get(), usize::MAX);
        while !chat.stale.is_empty() {
            chat.render(&ctx, area, &mut buf);
        }
        assert_eq!(model.scroll_extent.get(), chat.total_rows - 10);
    }

    #[test]
    fn lazy_layout_converges_to_exact_layout() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("lazy".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        for i in 0..2000 {
            let text = format!("entry {i} ").repeat(1 + i % 7);
            model.entries.push(Entry::Notice(text));
            model.entry_ids.push(format!("id-{i}"));
        }
        let theme = Theme::default();
        let render = |chat: &mut Chat, model: &Model, area: Rect| {
            let mut buf = Buffer::empty(area);
            chat.render(
                &Ctx {
                    model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            buf
        };
        let exact = |model: &Model, area: Rect| {
            let mut chat = Chat {
                exact_layout: true,
                ..Default::default()
            };
            let buf = render(&mut chat, model, area);
            (chat, buf)
        };
        let wide = Rect::new(0, 0, 80, 10);
        let narrow = Rect::new(0, 0, 30, 10);
        let mut chat = Chat::default();
        let first = render(&mut chat, &model, wide);
        assert!(chat.entry_visits < 100, "visited {}", chat.entry_visits);
        assert_eq!(first, exact(&model, wide).1);

        // Width change re-lays out only the window near the viewport.
        let before = chat.entry_visits;
        let resized = render(&mut chat, &model, narrow);
        assert!(chat.entry_visits - before < 100);
        assert_eq!(resized, exact(&model, narrow).1);

        // Idle frames refill estimated entries until the layout is exact.
        for _ in 0..200 {
            if chat.stale.is_empty() {
                break;
            }
            render(&mut chat, &model, narrow);
        }
        assert!(chat.stale.is_empty());
        let (reference, _) = exact(&model, narrow);
        assert_eq!(chat.row_ends, reference.row_ends);
        assert_eq!(chat.total_rows, reference.total_rows);

        // Jumping to the top of a freshly resized transcript shows exact rows.
        render(&mut chat, &model, wide);
        model.scroll_from_bottom = usize::MAX;
        let top = render(&mut chat, &model, wide);
        let (_, expected) = exact(&model, wide);
        assert_eq!(top, expected);
    }

    #[test]
    fn code_cards_preserve_multiline_syntax_state_and_allow_disabling_it() {
        use super::*;
        let source = "/* comment\ncontinued\n*/\nfn main() {}";
        let theme = crate::theme::Theme::default();
        let row = rness_kernel::presentation::StyledLine {
            block: Some(
                serde_json::json!({"kind":"code","text":source,"language":"rust","line_numbers":false}),
            ),
            ..Default::default()
        };
        let rendered = card_rows(row.clone(), 60, &theme);
        let expected = crate::core::highlight::highlight_code(source, "rust").unwrap();
        assert_eq!(rendered[1].spans[1].style.fg, expected[1].spans[0].style.fg);
        let mut plain = row;
        plain.block.as_mut().unwrap()["syntax_highlight"] = serde_json::json!(false);
        let plain = card_rows(plain, 60, &theme);
        assert_eq!(plain[1].spans[1].content, "continued");
        assert_eq!(plain[1].spans[1].style.fg, theme.code_block.fg);
    }

    #[test]
    fn limited_code_cards_match_full_prefix_and_preserve_fallbacks() {
        use super::*;
        let theme = crate::theme::Theme::default();
        let source = "/* 界🙂\ncontinued\n*/\nlet café = 1;\n".repeat(25);
        for (language, enabled) in [("rust", true), ("unknown", true), ("rust", false)] {
            let row = crate::modules::tool_cards::CardLine {
                block: Some(serde_json::json!({
                    "kind":"code", "text":source, "language":language,
                    "syntax_highlight":enabled, "start_line":42
                })),
                ..Default::default()
            };
            let full = card_rows(row.clone(), 40, &theme);
            assert_eq!(full.len(), 100);
            for limit in [0, 1, 2, 3, 6, 100, usize::MAX] {
                let bounded = card_rows_limited(row.clone(), 40, &theme, limit);
                assert_eq!(bounded.len(), limit.min(100));
                assert_eq!(bounded, full[..full.len().min(limit)]);
            }
            assert_eq!(row.block.as_ref().unwrap()["text"], source);
        }
        for block in [
            None,
            Some(serde_json::json!({"kind":"diff", "language":"rust",
                "before":"/* old\ncomment */\n", "after":"/* new\ncomment */",
                "summary":true, "context_lines":1})),
        ] {
            let row = crate::modules::tool_cards::CardLine {
                text: "ordinary row".into(),
                block,
                ..Default::default()
            };
            let full = card_rows(row.clone(), 40, &theme);
            for limit in [0, 1, 2] {
                assert_eq!(card_rows_limited(row.clone(), 40, &theme, limit), full);
            }
        }
        let oversized = crate::modules::tool_cards::CardLine {
            block: Some(serde_json::json!({"kind":"code", "text":"界".repeat(100_000)})),
            ..Default::default()
        };
        assert_eq!(
            card_rows_limited(oversized.clone(), 40, &theme, 0),
            card_rows(oversized, 40, &theme),
        );
    }

    #[test]
    fn structured_code_and_diffs_are_terminal_safe() {
        use super::*;
        use crate::theme::Theme;
        let theme = Theme::default();
        let source = "\tfunc main() {\n\t界\tprintln(\"hi\")\x1b[31m\x07\r\n}\n\n\t\n";
        let clean = source.lines().map(sanitize).collect::<Vec<_>>().join("\n");
        for kind in ["code", "diff"] {
            for language in ["go", "unknown"] {
                for highlight in [true, false] {
                    let card = |text: &str| crate::modules::tool_cards::CardLine {
                        block: Some(serde_json::json!({
                            "kind":kind, "text":text, "before":"", "after":text,
                            "language":language, "syntax_highlight":highlight,
                            "line_numbers":true, "fragment":true
                        })),
                        ..Default::default()
                    };
                    let rows = card_rows(card(source), 80, &theme);
                    assert_eq!(
                        rows,
                        card_rows(card(&clean), 80, &theme),
                        "kind={kind}, language={language}, highlight={highlight}"
                    );
                    let area = Rect::new(0, 0, 80, 10);
                    let mut buf = Buffer::empty(area);
                    render_bottom_anchored(&rows, 0, area, &mut buf);
                    assert!(buf
                        .content
                        .iter()
                        .all(|cell| !cell.symbol().chars().any(char::is_control)));
                }
            }
        }
    }

    #[test]
    fn code_preview_matches_full_layout_and_expansion_restores_source() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::ToolResult {
            call: "c".into(),
            name: "Read".into(),
            output: String::new(),
            is_error: false,
        });
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        for source in [
            "/* 界🙂\ncontinued comment\n*/\nlet café = 1;\n".repeat(25),
            format!("let text = \"{}\";", "界🙂é".repeat(100)),
            "one\ntwo".into(),
        ] {
            for width in [16, 60] {
                for wrap in [false, true] {
                    let card = vec![
                        crate::modules::tool_cards::CardLine {
                            text: "Read".into(),
                            is_header: true,
                            structured: true,
                            ..Default::default()
                        },
                        crate::modules::tool_cards::CardLine {
                            block: Some(serde_json::json!({"kind":"code", "text":source,
                                "language":"rust", "line_numbers":false})),
                            structured: true,
                            ..Default::default()
                        },
                    ];
                    let full: Vec<_> = card
                        .iter()
                        .enumerate()
                        .flat_map(|(i, row)| {
                            card_rows(row.clone(), width, &theme).into_iter().flat_map(
                                move |line| visual_rows(line, usize::from(width), i != 0 && wrap),
                            )
                        })
                        .collect();
                    let mut chat = Chat {
                        config: serde_json::json!({"tool":{"display":"preview", "output":{"wrap":wrap}}}),
                        ..Default::default()
                    };
                    chat.cards.insert("c".into(), card);
                    let area = Rect::new(0, 0, width, 10);
                    for preview in [0usize, 1, 3, 100] {
                        chat.config["tool"]["preview_lines"] = serde_json::json!(preview);
                        for expanded in [false, true, false] {
                            chat.expanded.insert("c".into(), expanded);
                            chat.render(&ctx, area, &mut Buffer::empty(area));
                            let mut expected = full.clone();
                            let limit = if expanded { usize::MAX } else { preview + 1 };
                            if expected.len() > limit {
                                expected.truncate(limit);
                                if limit > 1 {
                                    expected.push(Line::styled("… more lines", theme.dim));
                                }
                            }
                            let expected = panel(
                                expected,
                                &chat.config["tool"],
                                width,
                                &theme,
                                theme.tool_output,
                            );
                            assert_eq!(
                                chat.entry_cache[0].2, expected,
                                "width={width}, wrap={wrap}, preview={preview}, expanded={expanded}"
                            );
                            assert_eq!(
                                chat.cards.get(&"c".into()).unwrap()[1]
                                    .block
                                    .as_ref()
                                    .unwrap()["text"],
                                source
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn error_visibility_is_independent_of_notice_visibility() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::Notice("failure".into()));
        model.entries.push(Entry::Notice("ordinary notice".into()));
        model.error_entries.insert(0);
        let mut chat = Chat {
            config: serde_json::json!({"spacing":0,"error":{"visible":false}}),
            ..Default::default()
        };
        let area = Rect::new(0, 0, 40, 5);
        let theme = Theme::default();
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.total_rows, 1);
        let text = (0..40).map(|x| buf[(x, 4)].symbol()).collect::<String>();
        assert!(text.contains("ordinary notice"));
        assert!(!text.contains("failure"));
    }

    #[test]
    fn configured_thinking_renders_markdown_before_previewing() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::Assistant {
            model: "fake".into(),
            content: vec![ContentPart::Thinking {
                text: "**Bold thought**".into(),
                signature: None,
            }],
        });
        model.entry_ids.push("thinking-1".into());
        let theme = Theme::default();
        let mut chat = Chat {
            config: serde_json::json!({"thinking":{"visible":true,"display":"preview","preview_lines":3}}),
            ..Default::default()
        };
        let area = Rect::new(0, 0, 40, 8);
        let mut buffer = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buffer,
        );
        let rendered = chat.entry_cache[0]
            .2
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(rendered.contains("Bold thought"), "{rendered:?}");
        assert!(!rendered.contains("**"));
    }

    #[test]
    fn message_display_limits_visual_rows_without_mutating_content() {
        use super::*;
        let original = vec![Line::raw("abcdefghij")];
        let options = serde_json::json!({"display":"preview","preview_lines":2,"padding":{"left":1,"right":1}});
        let rows = message_rows(original.clone(), &options, 5);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "abc"
        );
        assert_eq!(
            rows[1]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "def"
        );
        assert!(message_rows(
            original.clone(),
            &serde_json::json!({"display":"collapsed"}),
            5
        )
        .is_empty());
        assert_eq!(
            message_rows(
                original.clone(),
                &serde_json::json!({"display":"expanded"}),
                5
            ),
            original
        );
    }

    #[test]
    fn bounded_layout_stops_before_consuming_large_spans() {
        use super::*;
        let rows = visual_rows_limited(Line::raw("x".repeat(1_000_000)), 80, true, 3);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.width() == 80));
        assert!(visual_rows_limited(Line::raw("hidden"), 80, true, 0).is_empty());
    }

    #[test]
    fn oversized_right_header_stays_inside_card() {
        use super::*;
        let row = rness_kernel::presentation::StyledLine {
            text: "left".into(),
            right: vec![rness_kernel::presentation::StyledSpan {
                text: "long status".into(),
                style: serde_json::Value::Null,
            }],
            ..Default::default()
        };
        let rendered = card_line(row, 4, &crate::theme::Theme::default());
        assert_eq!(rendered.width(), 4);
        assert_eq!(
            rendered
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "long"
        );
    }

    #[test]
    fn delayed_card_publication_rebuilds_when_result_was_not_indexed() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.history_epoch = 1;
        model.history_revision = 1;
        model.entries.push(Entry::ToolResult {
            call: "call".into(),
            name: "Bash".into(),
            output: "fallback".into(),
            is_error: false,
        });
        model.entry_ids.push("result".into());
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 8);
        let mut chat = Chat::default();
        let mut buffer = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buffer,
        );
        chat.cached_calls.clear();
        chat.cards.insert(
            "call".into(),
            vec![rness_kernel::presentation::StyledLine {
                text: "custom card".into(),
                ..Default::default()
            }],
        );
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buffer,
        );
        let rendered = chat.entry_cache[0]
            .2
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(rendered.contains("custom card"), "{rendered:?}");
        assert!(!rendered.contains("fallback"));
    }

    #[test]
    fn builtin_card_displays_requested_arguments_and_duration() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::Assistant {
            model: "fake".into(),
            content: vec![ContentPart::ToolUse {
                call: "c".into(),
                name: "Read".into(),
                args: serde_json::json!({"path":"a.rs"}),
            }],
        });
        model.entries.push(Entry::ToolResult {
            call: "c".into(),
            name: "Read".into(),
            output: "content".into(),
            is_error: false,
        });
        model.tool_durations.insert("c".into(), 42);
        let mut chat = Chat {
            config: serde_json::json!({"tool":{"display":"expanded","header":{"show_duration":true},"arguments":{"visible":true}}}),
            ..Default::default()
        };
        let theme = Theme::default();
        let area = Rect::new(0, 0, 60, 10);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let text = (0..10)
            .flat_map(|y| (0..60).map(move |x| (x, y)))
            .map(|p| buf[p].symbol())
            .collect::<String>();
        assert!(text.contains("Read · 42 ms"));
        assert!(text.contains("a.rs"));
    }

    #[test]
    fn terminal_sanitizer_handles_osc_and_nonletter_csi() {
        assert_eq!(
            sanitize("\u{1b}]8;;https://example.com\u{1b}\\link\u{1b}]8;;\u{1b}\\"),
            "link"
        );
        assert_eq!(sanitize("a\u{1b}[1~b"), "ab");
        assert_eq!(sanitize("界\tx"), "界      x");
    }

    #[test]
    fn terminal_tool_visibility_and_cancelled_state_are_applied() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::ToolResult {
            call: "c".into(),
            name: "Read".into(),
            output: "output".into(),
            is_error: true,
        });
        model.cancelled_tools.insert("c".into());
        let theme = Theme::default();
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        let mut chat = Chat {
            config: serde_json::json!({"tool":{"header":{"show_status":true},"states":{"cancelled":{"display":"collapsed"}}}}),
            ..Default::default()
        };
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.total_rows, 1);
        assert!(chat.entry_cache[0].2[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
            .contains("cancelled"));
        chat.config["tool"]["visible"] = serde_json::json!(false);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.total_rows, 0);
    }

    #[test]
    fn hidden_headers_do_not_consume_visual_preview_budget() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::ToolResult {
            call: "c".into(),
            name: "Read".into(),
            output: "abcdefghijklmnop".into(),
            is_error: false,
        });
        let theme = Theme::default();
        let mut chat = Chat {
            config: serde_json::json!({"tool":{"header":{"visible":false},"preview_lines":1}}),
            ..Default::default()
        };
        let area = Rect::new(0, 0, 4, 10);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.total_rows, 1);
        assert_eq!(
            (0..4).map(|x| buf[(x, 9)].symbol()).collect::<String>(),
            "abcd"
        );
        chat.config["tool"]["display"] = serde_json::json!("collapsed");
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.total_rows, 0);
    }

    #[test]
    fn visual_rows_preserve_graphemes_and_support_clipping() {
        use super::*;
        let text = "a\u{301}bc";
        let rows = visual_rows(Line::raw(text), 1, true);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].spans[0].content, "a\u{301}");
        let clipped = visual_rows(Line::raw("abcdef"), 3, false);
        assert_eq!(clipped.len(), 1);
        assert_eq!(
            clipped[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "abc"
        );
    }

    #[test]
    fn provider_notice_wraps_without_losing_cause() {
        use super::*;
        use crate::{app::Model, theme::Theme};

        let mut model = Model::new("qa".into(), "fake".into());
        let text = "Provider error (fake): anthropic: stream ended before message_stop (connection closed or incomplete response)";
        model.entries.push(Entry::Notice(text.into()));
        let theme = Theme::default();
        for width in [40, 80, 120] {
            let area = Rect::new(0, 0, width, 12);
            let mut buf = Buffer::empty(area);
            Chat {
                cards: CardCache::default(),
                config: serde_json::Value::Null,
                focused_call: None,
                expanded: Default::default(),
                session: None,
                thinking_expanded: Default::default(),
                card_rows: Default::default(),
                total_rows: 0,
                viewport_height: 0,
                focused_thinking: None,
                last_area: Rect::default(),
                ..Default::default()
            }
            .render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            let rendered = (0..area.height)
                .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                rendered.split_whitespace().collect::<Vec<_>>(),
                text.split_whitespace().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn unconfigured_user_lines_wrap_under_the_prompt_marker() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::User {
            content: vec![ContentPart::Text {
                text: "abcdefghijklmnop\nxy".into(),
            }],
            source: None,
        });
        let theme = Theme::default();
        let mut chat = Chat::default();
        let area = Rect::new(0, 0, 8, 6);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let rows: Vec<String> = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .filter(|row| !row.is_empty())
            .collect();
        assert_eq!(rows, vec!["> abcdef", "  ghijkl", "  mnop", "  xy"]);
    }

    #[test]
    fn message_background_fills_padding_and_wrapped_rows() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use ratatui::style::Color;
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::User {
            content: vec![ContentPart::Text {
                text: "abcdefghijk".into(),
            }],
            source: None,
        });
        let theme = Theme::default();
        let mut chat = Chat {
            cards: CardCache::default(),
            config: serde_json::json!({
                "spacing":0,"user":{"marker":false,"padding":{"left":1,"right":1,"top":1},"style":{"bg":"#3c3836"}}
            }),
            focused_call: None,
            expanded: Default::default(),
            session: None,
            thinking_expanded: Default::default(),
            card_rows: Default::default(),
            total_rows: 0,
            viewport_height: 0,
            focused_thinking: None,
            last_area: Rect::default(),
            ..Default::default()
        };
        let area = Rect::new(0, 0, 8, 3);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        for y in 0..3 {
            for x in 0..8 {
                assert_eq!(buf[(x, y)].bg, Color::Rgb(60, 56, 54));
            }
        }
        assert_eq!(
            (0..8).map(|x| buf[(x, 1)].symbol()).collect::<String>(),
            " abcdef "
        );
        assert_eq!(
            (0..8).map(|x| buf[(x, 2)].symbol()).collect::<String>(),
            " ghijk  "
        );
    }

    #[test]
    fn running_subagent_cards_expand_and_update_without_switching_sessions() {
        use super::*;
        use crate::{
            app::{LiveStep, Model},
            theme::Theme,
        };
        let mut model = Model::new("parent".into(), "fake".into());
        model.live = Some(LiveStep {
            running_tools: vec![
                ("a".into(), "subagent".into()),
                ("b".into(), "subagent".into()),
            ],
            ..Default::default()
        });
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let mut chat = Chat {
            config: serde_json::json!({"tool":{"display":"collapsed"}}),
            session: Some("parent".into()),
            ..Default::default()
        };
        for call in ["a", "b"] {
            chat.cards.insert(
                call.into(),
                vec![
                    crate::modules::tool_cards::CardLine {
                        text: format!("{call} running"),
                        is_header: true,
                        ..Default::default()
                    },
                    crate::modules::tool_cards::CardLine {
                        text: "Bash cargo test".into(),
                        ..Default::default()
                    },
                ],
            );
        }
        let area = Rect::new(0, 0, 50, 10);
        let mut buf = Buffer::empty(area);
        chat.render(&ctx, area, &mut buf);
        assert!(chat.on_binding(&ctx, "toggle_tool").handled);
        chat.render(&ctx, area, &mut buf);
        assert_eq!(chat.expanded.get("b"), Some(&true));
        assert_eq!(chat.expanded.get("a"), None);
        assert!(buf
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("Bash cargo test"));
        chat.cards.insert(
            "b".into(),
            vec![crate::modules::tool_cards::CardLine {
                text: "tests passed".into(),
                ..Default::default()
            }],
        );
        chat.render(&ctx, area, &mut buf);
        assert!(buf
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
            .contains("tests passed"));
    }

    #[test]
    fn tool_focus_and_expansion_use_call_identity_and_respect_disabled_keys() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = Model::new("qa".into(), "fake".into());
        for call in ["a", "b"] {
            model.entries.push(Entry::ToolResult {
                call: call.into(),
                name: "Bash".into(),
                output: "one\ntwo\nthree".into(),
                is_error: false,
            });
        }
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let mut chat = Chat {
            cards: CardCache::default(),
            config: serde_json::json!({"tool":{"display":"collapsed"}}),
            focused_call: None,
            expanded: Default::default(),
            session: Some("qa".into()),
            thinking_expanded: Default::default(),
            card_rows: Default::default(),
            total_rows: 0,
            viewport_height: 0,
            focused_thinking: None,
            last_area: Rect::default(),
            ..Default::default()
        };
        let toggle = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(chat.on_key(&ctx, toggle).handled);
        assert_eq!(chat.expanded.get("b"), Some(&true));
        chat.on_key(&ctx, KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        chat.on_key(&ctx, toggle);
        assert_eq!(chat.expanded.get("a"), Some(&true));
        assert_eq!(chat.expanded.get("b"), Some(&true));
        chat.config["keys"] = serde_json::json!({"toggle_tool":false});
        assert!(!chat.on_key(&ctx, toggle).handled);
        assert!(!chat
            .binding_help()
            .iter()
            .any(|line| line.contains("toggle_tool")));
        chat.config["keys"] = serde_json::json!({"toggle_tool":"f8"});
        assert!(chat
            .binding_help()
            .iter()
            .any(|line| line.contains("F(8)") && line.contains("toggle_tool")));
        assert!(!chat.on_key(&ctx, toggle).handled);
        assert!(chat.on_key(&ctx, KeyEvent::from(KeyCode::F(8))).handled);
        chat.config["keys"] = serde_json::json!({"previous_tool":"f8", "toggle_tool":"f8"});
        chat.focused_call = Some("b".into());
        let before = chat.expanded.get("b").copied().unwrap_or(false);
        assert!(chat.on_binding(&ctx, "toggle_tool").handled);
        assert_eq!(chat.focused_call.as_deref(), Some("b"));
        assert_eq!(chat.expanded.get("b"), Some(&!before));
    }

    #[test]
    fn navigation_returns_scroll_action_and_thinking_toggle_is_reversible() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::ToolResult {
            call: "a".into(),
            name: "Read".into(),
            output: "text".into(),
            is_error: false,
        });
        let theme = Theme::default();
        let mut chat = Chat {
            cards: CardCache::default(),
            config: serde_json::json!({"tool":{}}),
            focused_call: None,
            expanded: Default::default(),
            session: Some("qa".into()),
            thinking_expanded: Default::default(),
            card_rows: std::collections::HashMap::from([("a".into(), 10)]),
            total_rows: 100,
            viewport_height: 20,
            focused_thinking: None,
            last_area: Rect::default(),
            ..Default::default()
        };
        let outcome = chat.on_key(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
        );
        assert!(matches!(
            outcome.actions.as_slice(),
            [crate::app::Action::ScrollUp(70)]
        ));
        let toggle = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT);
        assert!(
            !chat
                .on_key(
                    &Ctx {
                        model: &model,
                        theme: &theme
                    },
                    toggle
                )
                .handled
        );
    }

    #[test]
    fn diff_blocks_keep_offsets_and_full_width_backgrounds() {
        use super::*;
        let row = crate::modules::tool_cards::CardLine {
            block: Some(serde_json::json!({
                "kind":"diff","before":"old\n","after":"new\n","old_start":42,"new_start":42,
                "styles":{"removed":{"bg":"#542525"},"added":{"bg":"#294b2d"}}
            })),
            ..Default::default()
        };
        let lines = card_rows(row, 30, &crate::theme::Theme::default());
        assert_eq!(lines.len(), 2);
        let text = |line: &Line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        assert!(text(&lines[0]).starts_with("  42 - old"));
        assert!(text(&lines[1]).starts_with("  42 + new"));
        assert_eq!(lines[1].width(), 30);
        assert_eq!(
            lines[1].spans.last().unwrap().style.bg,
            Some(ratatui::style::Color::Rgb(41, 75, 45))
        );
    }

    #[test]
    fn diff_context_omits_distant_lines_and_reports_counts() {
        use super::*;
        let before = (0..30).map(|n| format!("line {n}\n")).collect::<String>();
        let after = before.replace("line 15\n", "changed\n");
        let row = crate::modules::tool_cards::CardLine {
            block: Some(serde_json::json!({
                "kind":"diff","before":before,"after":after,"context_lines":1,"summary":true
            })),
            ..Default::default()
        };
        let lines = card_rows(row, 50, &crate::theme::Theme::default());
        let text = lines
            .iter()
            .flat_map(|l| &l.spans)
            .map(|s| s.content.as_ref())
            .collect::<String>();
        assert!(text.contains("Added 1 lines, removed 1 lines"));
        assert!(text.contains("line 14"));
        assert!(text.contains("line 16"));
        assert!(!text.contains("line 0"));
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn expansion_keeps_focused_header_visible_at_actual_width() {
        use super::*;
        use crate::{
            app::{Action, Model},
            theme::Theme,
        };
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        for width in [24, 60, 100] {
            let mut model = Model::new("qa".into(), "fake".into());
            for id in ["first", "last"] {
                model.entries.push(Entry::ToolResult {
                    call: id.into(),
                    name: id.into(),
                    output: (0..40).map(|i| format!("output line {i}\n")).collect(),
                    is_error: false,
                });
            }
            let theme = Theme::default();
            let mut chat = Chat {
                config: serde_json::json!({"tool":{"display":"collapsed"}}),
                ..Default::default()
            };
            let area = Rect::new(0, 0, width, 10);
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut Buffer::empty(area),
            );
            for action in chat
                .on_key(
                    &Ctx {
                        model: &model,
                        theme: &theme,
                    },
                    KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
                )
                .actions
            {
                match action {
                    Action::ScrollUp(n) => model.scroll_from_bottom += n,
                    Action::ScrollDown(n) => {
                        model.scroll_from_bottom = model.scroll_from_bottom.saturating_sub(n)
                    }
                    _ => {}
                }
            }
            let mut buf = Buffer::empty(area);
            chat.render(
                &Ctx {
                    model: &model,
                    theme: &theme,
                },
                area,
                &mut buf,
            );
            let top = (0..width).map(|x| buf[(x, 0)].symbol()).collect::<String>();
            assert!(top.contains("last"), "width={width}: {top}");
        }
    }

    #[test]
    fn live_thinking_expansion_survives_notices_and_multiple_blocks() {
        use super::*;
        use crate::{
            app::{LiveStep, Model},
            theme::Theme,
        };
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = Model::new("qa".into(), "fake".into());
        model.live = Some(LiveStep {
            thinking: "one\ntwo\nthree".into(),
            ..Default::default()
        });
        let theme = Theme::default();
        let mut chat = Chat {
            config: serde_json::json!({"thinking":{"display":"collapsed"}}),
            ..Default::default()
        };
        let toggle = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT);
        assert!(
            chat.on_key(
                &Ctx {
                    model: &model,
                    theme: &theme
                },
                toggle
            )
            .handled
        );
        model
            .entries
            .push(Entry::Notice("intervening event".into()));
        let area = Rect::new(0, 0, 40, 12);
        let mut buf = Buffer::empty(area);
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        assert_eq!(chat.focused_thinking, Some((0, 0)));
        model.live = None;
        model.entries.push(Entry::Assistant {
            model: "fake".into(),
            content: vec![
                ContentPart::Text {
                    text: "before thinking".into(),
                },
                ContentPart::Thinking {
                    text: "one\ntwo\nthree".into(),
                    signature: None,
                },
                ContentPart::Text {
                    text: "between blocks".into(),
                },
                ContentPart::Thinking {
                    text: "separate block".into(),
                    signature: None,
                },
            ],
        });
        chat.render(
            &Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buf,
        );
        let text = (0..12)
            .flat_map(|y| (0..40).map(move |x| (x, y)))
            .map(|p| buf[p].symbol())
            .collect::<String>();
        assert!(text.contains("three"));
        assert_eq!(chat.thinking_expanded.get(&(0, 0)), Some(&true));
        assert!(!text.contains("separate block"));
        let next = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT);
        assert!(
            chat.on_key(
                &Ctx {
                    model: &model,
                    theme: &theme
                },
                next
            )
            .handled
        );
        assert_eq!(chat.focused_thinking, Some((0, 1)));
        assert!(
            chat.on_key(
                &Ctx {
                    model: &model,
                    theme: &theme
                },
                toggle
            )
            .handled
        );
        assert_eq!(chat.thinking_expanded.get(&(0, 1)), Some(&true));
        assert_eq!(chat.thinking_expanded.get(&(0, 0)), Some(&true));
    }

    #[test]
    fn thinking_bindings_are_overridable_and_disableable() {
        use super::*;
        use crate::{app::Model, theme::Theme};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = Model::new("qa".into(), "fake".into());
        model.entries.push(Entry::Assistant {
            model: "fake".into(),
            content: vec![
                ContentPart::Thinking {
                    text: "one".into(),
                    signature: None,
                },
                ContentPart::Thinking {
                    text: "two".into(),
                    signature: None,
                },
            ],
        });
        let theme = Theme::default();
        let ctx = Ctx {
            model: &model,
            theme: &theme,
        };
        let mut chat = Chat {
            config: serde_json::json!({"keys":{
                "previous_thinking":"f6","next_thinking":false,"toggle_thinking":"f7"
            }}),
            ..Default::default()
        };
        assert!(
            !chat
                .on_key(&ctx, KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT))
                .handled
        );
        assert!(
            !chat
                .on_key(&ctx, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT))
                .handled
        );
        assert!(
            !chat
                .on_key(&ctx, KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT))
                .handled
        );
        assert!(
            chat.on_key(&ctx, KeyEvent::new(KeyCode::F(7), KeyModifiers::NONE))
                .handled
        );
        assert!(
            chat.on_key(&ctx, KeyEvent::new(KeyCode::F(6), KeyModifiers::NONE))
                .handled
        );
        assert_eq!(chat.focused_thinking, Some((0, 0)));
    }

    #[test]
    fn tabs_expand_to_8_col_stops() {
        assert_eq!(sanitize("1\tuse std;"), "1       use std;");
        assert_eq!(sanitize("12345678\tx"), "12345678        x");
    }

    #[test]
    fn ansi_escapes_and_control_chars_are_stripped() {
        assert_eq!(sanitize("\u{1b}[31mred\u{1b}[0m ok"), "red ok");
        assert_eq!(sanitize("bell\u{7}cr\r"), "bellcr");
    }

    #[test]
    fn plain_text_is_untouched() {
        assert_eq!(sanitize("  │ hola único"), "  │ hola único");
    }
}
