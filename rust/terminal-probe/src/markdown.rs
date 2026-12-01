use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};

/// The terminal uses the same double-tilde rule as the TS renderer.
pub fn render(source: &str) -> Text<'static> {
    let mut lines = vec![Line::default()];
    let mut strike = Vec::new();
    for (event, range) in Parser::new_ext(source, Options::ENABLE_STRIKETHROUGH).into_offset_iter()
    {
        let text = match event {
            Event::Start(Tag::Strikethrough) => {
                let raw = &source[range];
                let double = raw.starts_with("~~") && raw.ends_with("~~");
                strike.push(double);
                (!double).then_some("~".into())
            }
            Event::End(TagEnd::Strikethrough) => {
                strike.pop().filter(|value| !value).map(|_| "~".into())
            }
            Event::Text(text) | Event::Code(text) => Some(text.into_string()),
            Event::SoftBreak | Event::HardBreak | Event::End(TagEnd::Paragraph) => {
                lines.push(Line::default());
                None
            }
            _ => None,
        };
        if let Some(text) = text {
            let style = if strike.contains(&true) {
                Style::default().add_modifier(Modifier::CROSSED_OUT)
            } else {
                Style::default()
            };
            lines
                .last_mut()
                .expect("one output line exists")
                .spans
                .push(Span::styled(text, style));
        }
    }
    Text::from(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strikes_only_doubled_tildes_when_stream_completes_a_span() {
        assert_eq!(render("~~待确认").lines[0].to_string(), "~~待确认");
        let rendered = render("~字面~ 和 ~~已替换~~");
        assert_eq!(rendered.lines[0].to_string(), "~字面~ 和 已替换");
        let struck: Vec<_> = rendered.lines[0]
            .spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(struck, ["已替换"]);
    }
}
