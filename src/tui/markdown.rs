//! A reply's Markdown as terminal lines: headings bold without their #s, "-" and "1." for list items, code in its
//! own colour, quotes behind a bar, tables in columns. Everything is wrapped to the width given, CJK-aware.

use super::style::{dim, faint, span, Line, Role, Span, Style};
use super::width::{char_width, width};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// Pieces a line may break between: a run of spaces, one wide character, or a run of other characters.
fn pieces(spans: &[Span]) -> Vec<Span> {
    let mut out: Vec<Span> = vec![];
    for s in spans {
        let mut cur = String::new();
        let mut kind = 0u8;
        for ch in s.text.chars() {
            let k = if ch == ' ' { 1 } else if char_width(ch) == 2 { 2 } else { 3 };
            let closing = "，。、；：！？）」』】》〉〕］｝”’…—·％,.;:!?)".contains(ch);
            if !cur.is_empty() && (k != kind || k == 2) && !(closing && kind != 1) {
                out.push(span(std::mem::take(&mut cur), s.style));
            }
            cur.push(ch);
            if !closing || kind == 0 {
                kind = k;
            }
        }
        if !cur.is_empty() {
            out.push(span(cur, s.style));
        }
    }
    out
}

/// Styled text wrapped to `cells`, each line after the first starting with `rest` (the first with `first`).
pub fn wrap_spans(spans: &[Span], cells: usize, first: &Line, rest: &Line) -> Vec<Line> {
    let mut lines: Vec<Line> = vec![];
    let mut line = first.clone();
    let mut room = cells.saturating_sub(first.width()).max(1);
    let mut used = 0;
    let mut fresh = true;
    for piece in pieces(spans) {
        if piece.text.contains('\n') {
            lines.push(std::mem::replace(&mut line, rest.clone()));
            room = cells.saturating_sub(rest.width()).max(1);
            used = 0;
            fresh = true;
            continue;
        }
        let w = width(&piece.text);
        let space = piece.text.starts_with(' ');
        if space && fresh {
            continue;
        }
        if used + w > room && used > 0 {
            trim_end(&mut line);
            lines.push(std::mem::replace(&mut line, rest.clone()));
            room = cells.saturating_sub(rest.width()).max(1);
            used = 0;
            if space {
                fresh = true;
                continue;
            }
        }
        if w > room {
            for ch in piece.text.chars() {
                let cw = char_width(ch);
                if used + cw > room && used > 0 {
                    lines.push(std::mem::replace(&mut line, rest.clone()));
                    room = cells.saturating_sub(rest.width()).max(1);
                    used = 0;
                }
                line.push(ch.to_string(), piece.style);
                used += cw;
            }
        } else {
            line.push(piece.text, piece.style);
            used += w;
        }
        fresh = false;
    }
    trim_end(&mut line);
    lines.push(line);
    lines
}

fn trim_end(line: &mut Line) {
    while line.0.len() > 1 && line.0.last().is_some_and(|s| s.text.chars().all(|c| c == ' ')) {
        line.0.pop();
    }
    if let Some(last) = line.0.last_mut() {
        last.text = last.text.trim_end_matches(' ').to_string();
    }
}

struct Inline {
    spans: Vec<Span>,
    styles: Vec<Style>,
}

impl Inline {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or(Style::PLAIN)
    }
}

struct ListState {
    next: Option<u64>,
}

/// The Markdown `source` as lines at most `cells` wide.
pub fn render(source: &str, cells: usize) -> Vec<Line> {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut out: Vec<Line> = vec![];
    let mut inline = Inline { spans: vec![], styles: vec![] };
    let mut lists: Vec<ListState> = vec![];
    let mut quote = 0usize;
    let mut code: Option<String> = None;
    let mut heading: Option<u8> = None;
    let mut links: Vec<String> = vec![];
    let mut item_mark: Option<String> = None;
    let mut table: Option<Vec<Vec<Vec<Span>>>> = None;
    let mut head_rows = 0;
    let indent = |lists: &[ListState], quote: usize| -> Line {
        let mut l = Line::new();
        for _ in 0..quote {
            l.push("│ ", faint());
        }
        l.push(" ".repeat(lists.len().saturating_sub(1) * 2 + if lists.is_empty() { 0 } else { 2 }), Style::PLAIN);
        l
    };
    let gap = |out: &mut Vec<Line>| {
        if out.last().is_some_and(|l| l.width() > 0) {
            out.push(Line::new());
        }
    };
    let flush = |out: &mut Vec<Line>, inline: &mut Inline, lists: &[ListState], quote: usize, mark: &mut Option<String>| {
        if inline.spans.is_empty() && mark.is_none() {
            return;
        }
        let rest = indent(lists, quote);
        let first = match mark.take() {
            Some(m) => {
                let mut f = Line::new();
                for _ in 0..quote {
                    f.push("│ ", faint());
                }
                f.push(" ".repeat(lists.len().saturating_sub(1) * 2), Style::PLAIN);
                f.push(format!("{m:<2}"), dim());
                if m.len() >= 2 {
                    f.push(" ", Style::PLAIN);
                }
                f
            }
            None => rest.clone(),
        };
        let rest = if first.width() > rest.width() { Line::text(" ".repeat(first.width()), Style::PLAIN) } else { rest };
        out.extend(wrap_spans(&std::mem::take(&mut inline.spans), cells, &first, &rest));
    };
    for event in Parser::new_ext(source, options) {
        if let Some(rows) = table.as_mut() {
            match event {
                Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => rows.push(vec![]),
                Event::Start(Tag::TableCell) => {
                    if let Some(row) = rows.last_mut() {
                        row.push(vec![]);
                    }
                }
                Event::End(TagEnd::TableHead) => head_rows = rows.len(),
                Event::Text(t) => {
                    if let Some(cell) = rows.last_mut().and_then(|r| r.last_mut()) {
                        cell.push(span(t.to_string(), inline.style()));
                    }
                }
                Event::Code(t) => {
                    if let Some(cell) = rows.last_mut().and_then(|r| r.last_mut()) {
                        cell.push(span(t.to_string(), Style::role(Role::Code)));
                    }
                }
                Event::Start(Tag::Strong) => inline.styles.push(inline.style().bold()),
                Event::Start(Tag::Emphasis) => inline.styles.push(inline.style().italic()),
                Event::End(TagEnd::Strong | TagEnd::Emphasis) => {
                    inline.styles.pop();
                }
                Event::End(TagEnd::Table) => {
                    let rows = table.take().unwrap_or_default();
                    gap(&mut out);
                    out.extend(table_lines(&rows, head_rows, cells));
                    out.push(Line::new());
                }
                _ => {}
            }
            continue;
        }
        match event {
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                if lists.is_empty() {
                    out.push(Line::new());
                }
            }
            Event::Start(Tag::Heading { level, .. }) => {
                gap(&mut out);
                heading = Some(level as u8);
                let style = Style::PLAIN.bold();
                inline.styles.push(if level as u8 == 1 { Style { underline: true, ..style } } else { style });
            }
            Event::End(TagEnd::Heading(_)) => {
                inline.styles.pop();
                heading = None;
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                out.push(Line::new());
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                quote += 1;
                inline.styles.push(dim().italic());
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                inline.styles.pop();
                quote -= 1;
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                if lists.is_empty() {
                    gap(&mut out);
                }
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                if !lang.is_empty() {
                    let mut l = indent(&lists, quote);
                    l.push(lang, faint());
                    out.push(l);
                }
                code = Some(String::new());
            }
            Event::End(TagEnd::CodeBlock) => {
                let body = code.take().unwrap_or_default();
                for raw in body.trim_end_matches('\n').split('\n') {
                    let mut l = indent(&lists, quote);
                    l.push("  ", Style::PLAIN);
                    let room = cells.saturating_sub(l.width()).max(1);
                    let text = raw.replace('\t', "    ");
                    for (k, chunk) in super::width::wrap(&text, room).into_iter().enumerate() {
                        let mut row = if k == 0 { l.clone() } else { indent(&lists, quote) };
                        if k > 0 {
                            row.push("  ", Style::PLAIN);
                        }
                        row.push(chunk, Style::role(Role::Code));
                        out.push(row);
                    }
                }
                if lists.is_empty() {
                    out.push(Line::new());
                }
            }
            Event::Start(Tag::List(start)) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                if lists.is_empty() {
                    gap(&mut out);
                }
                lists.push(ListState { next: start });
            }
            Event::End(TagEnd::List(_)) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                lists.pop();
                if lists.is_empty() {
                    out.push(Line::new());
                }
            }
            Event::Start(Tag::Item) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                let mark = match lists.last_mut().and_then(|l| l.next.as_mut()) {
                    Some(n) => {
                        *n += 1;
                        format!("{}.", *n - 1)
                    }
                    None => "-".to_string(),
                };
                item_mark = Some(mark);
            }
            Event::End(TagEnd::Item) => flush(&mut out, &mut inline, &lists, quote, &mut item_mark),
            Event::TaskListMarker(done) => inline.spans.push(span(if done { "[x] " } else { "[ ] " }, dim())),
            Event::Start(Tag::Emphasis) => inline.styles.push(inline.style().italic()),
            Event::Start(Tag::Strong) => inline.styles.push(inline.style().bold()),
            Event::Start(Tag::Strikethrough) => inline.styles.push(Style { strike: true, ..inline.style() }),
            Event::Start(Tag::Link { dest_url, .. }) => {
                links.push(dest_url.to_string());
                inline.styles.push(Style { underline: true, fg: Some(super::style::Color::Role(Role::Link)), ..inline.style() });
            }
            Event::End(TagEnd::Link) => {
                inline.styles.pop();
                let url = links.pop().unwrap_or_default();
                let shown: String = inline.spans.iter().rev().take(1).map(|s| s.text.clone()).collect();
                if !url.is_empty() && shown != url && !url.starts_with('#') {
                    inline.spans.push(span(format!(" ({url})"), dim()));
                }
            }
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                inline.styles.pop();
            }
            Event::Start(Tag::Table(_)) => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                table = Some(vec![]);
                head_rows = 0;
            }
            Event::Text(t) => match code.as_mut() {
                Some(body) => body.push_str(&t),
                None => {
                    let style = if heading.is_some() || !inline.styles.is_empty() { inline.style() } else { Style::PLAIN };
                    inline.spans.push(span(t.to_string(), style));
                }
            },
            Event::Code(t) => inline.spans.push(span(t.to_string(), Style { fg: Some(super::style::Color::Role(Role::Code)), ..inline.style() })),
            Event::SoftBreak => inline.spans.push(span(" ", Style::PLAIN)),
            Event::HardBreak => inline.spans.push(span("\n", Style::PLAIN)),
            Event::Rule => {
                flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
                gap(&mut out);
                out.push(Line::text("─".repeat(cells.min(40)), faint()));
                out.push(Line::new());
            }
            Event::Html(t) | Event::InlineHtml(t) => inline.spans.push(span(t.trim_end_matches('\n').to_string(), dim())),
            Event::InlineMath(t) | Event::DisplayMath(t) => inline.spans.push(span(t.to_string(), Style::role(Role::Code))),
            Event::FootnoteReference(t) => inline.spans.push(span(format!("[{t}]"), dim())),
            _ => {}
        }
    }
    flush(&mut out, &mut inline, &lists, quote, &mut item_mark);
    while out.last().is_some_and(|l| l.width() == 0) {
        out.pop();
    }
    out
}

fn table_lines(rows: &[Vec<Vec<Span>>], head: usize, cells: usize) -> Vec<Line> {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let cell_w = |c: &[Span]| c.iter().map(|s| width(&s.text)).sum::<usize>();
    let mut widths: Vec<usize> = (0..cols).map(|i| rows.iter().filter_map(|r| r.get(i)).map(|c| cell_w(c)).max().unwrap_or(0)).collect();
    let total = |w: &[usize]| w.iter().sum::<usize>() + 3 * w.len().saturating_sub(1);
    while total(&widths) > cells && widths.iter().any(|w| *w > 6) {
        if let Some(widest) = widths.iter_mut().max() {
            *widest -= 1;
        }
    }
    let mut out = vec![];
    for (r, row) in rows.iter().enumerate() {
        let mut line = Line::new();
        for (i, w) in widths.iter().enumerate() {
            if i > 0 {
                line.push(" │ ", faint());
            }
            let cell = row.get(i).map(Vec::as_slice).unwrap_or(&[]);
            let fitted = Line::from(cell.to_vec()).fit(*w);
            let pad = w.saturating_sub(fitted.width());
            for s in fitted.0 {
                line.push(s.text, if r < head { s.style.bold() } else { s.style });
            }
            line.push(" ".repeat(pad), Style::PLAIN);
        }
        trim_end(&mut line);
        out.push(line);
        if r + 1 == head {
            out.push(Line::text(widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("─┼─"), faint()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(source: &str, cells: usize) -> Vec<String> {
        render(source, cells).iter().map(Line::plain).collect()
    }

    #[test]
    fn blocks_render_without_markup() {
        let md = "# Title\n\nHere is **bold** and `code`.\n\n- one\n- two\n\n1. first\n2. second\n\n```python\nprint('hi')\n```\n";
        assert_eq!(
            text(md, 40),
            vec!["Title", "", "Here is bold and code.", "", "- one", "- two", "", "1. first", "2. second", "", "python", "  print('hi')"]
        );
    }

    #[test]
    fn paragraphs_wrap_with_list_indent_and_cjk() {
        assert_eq!(text("- alpha beta gamma delta", 12), vec!["- alpha beta", "  gamma", "  delta"]);
        assert_eq!(text("中文的段落需要换行显示", 10), vec!["中文的段落", "需要换行显", "示"]);
    }

    #[test]
    fn tables_line_up_in_columns() {
        let lines = text("| a | bb |\n|---|---|\n| ccc | d |\n", 40);
        assert_eq!(lines, vec!["a   │ bb", "────┼───", "ccc │ d"]);
    }

    #[test]
    fn nested_lists_and_quotes() {
        assert_eq!(text("- a\n  - b\n", 20), vec!["- a", "  - b"]);
        assert_eq!(text("> quoted", 20), vec!["│ quoted"]);
    }
}
