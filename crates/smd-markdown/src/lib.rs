//! Exact-source CommonMark views. Parser-local node numbers are not stable SMD IDs.
//!
//! Original bytes are never reconstructed from rendered events. Block/outline
//! views index those bytes, and a separate coverage partition retains syntax the
//! event iterator does not expose (blank lines, a BOM, and opaque extensions).

use std::{cmp::Reverse, collections::BinaryHeap, fmt, ops::Range, sync::Arc};

use pulldown_cmark::{Event, Options, Parser, Tag, html};
use serde::{Deserialize, Serialize};

/// CommonMark profile interpreted by this adapter.
pub const DIALECT: &str = "commonmark-0.31.2";
/// A deliberately bounded document limit, checked before parsing.
pub const MAX_SOURCE_BYTES: usize = 100 * 1024 * 1024;
/// Avoid unbounded adapter recursion/metadata on adversarial containers.
pub const MAX_BLOCK_DEPTH: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Document,
    Paragraph,
    Heading,
    CodeBlock,
    List,
    ListItem,
    Quote,
    HtmlBlock,
    ThematicBreak,
    ReferenceDefinition,
    Opaque,
    Trivia,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub id: usize,
    pub parent: Option<usize>,
    pub kind: BlockKind,
    pub range: Range<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Section {
    /// Local block number of the heading that introduces this section.
    pub heading: usize,
    /// Local block number of the parent heading (not a section-array index).
    pub parent: Option<usize>,
    pub level: u8,
    pub title: String,
    pub range: Range<usize>,
}

/// Effective reference definitions. Duplicate losing definitions are preserved
/// in source coverage but are not advertised as effective references.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReferenceDefinition {
    pub label: String,
    pub destination: String,
    pub title: Option<String>,
    pub range: Range<usize>,
    pub block: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    Block,
    Trivia,
    Opaque,
}

/// One source partition entry. Top-level coverage and each parent's child
/// partition are ordered, non-overlapping, and exactly cover their parent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceSegment {
    pub range: Range<usize>,
    pub kind: SegmentKind,
    pub block: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseError {
    SourceTooLarge { bytes: usize, limit: usize },
    TooDeep { limit: usize },
    InvalidRange { start: usize, end: usize },
    SplitUtf8 { offset: usize },
    SplitCrLf { offset: usize },
    InvalidParserSpan,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceTooLarge { bytes, limit } => {
                write!(f, "source has {bytes} bytes; limit is {limit}")
            }
            Self::TooDeep { limit } => write!(f, "block nesting exceeds {limit}"),
            Self::InvalidRange { start, end } => write!(f, "invalid source range {start}..{end}"),
            Self::SplitUtf8 { offset } => write!(f, "offset {offset} splits a UTF-8 scalar"),
            Self::SplitCrLf { offset } => write!(f, "offset {offset} splits a CRLF pair"),
            Self::InvalidParserSpan => f.write_str("parser returned inconsistent source spans"),
        }
    }
}

impl std::error::Error for ParseError {}

#[derive(Clone, Debug)]
pub struct ParsedDocument {
    source: Arc<str>,
    blocks: Vec<Block>,
    sections: Vec<Section>,
    references: Vec<ReferenceDefinition>,
    partitions: Vec<Vec<SourceSegment>>,
    preamble: Range<usize>,
}

impl ParsedDocument {
    pub fn parse(source: impl Into<Arc<str>>) -> Result<Self, ParseError> {
        let source = source.into();
        if source.len() > MAX_SOURCE_BYTES {
            return Err(ParseError::SourceTooLarge {
                bytes: source.len(),
                limit: MAX_SOURCE_BYTES,
            });
        }
        let parser = Parser::new_ext(&source, Options::empty());
        // RefDefs uses a hash map; sort by source position so metadata is deterministic.
        let mut refs = parser
            .reference_definitions()
            .iter()
            .map(|(label, definition)| {
                (
                    label.to_string(),
                    definition.dest.to_string(),
                    definition.title.as_ref().map(ToString::to_string),
                    definition.span.clone(),
                )
            })
            .collect::<Vec<_>>();
        refs.sort_by_key(|(_, _, _, range)| (range.start, range.end));

        let mut blocks = vec![Block {
            id: 0,
            parent: None,
            kind: BlockKind::Document,
            range: 0..source.len(),
        }];
        let mut open_blocks = vec![0];
        let mut tag_frames = Vec::<Option<usize>>::new();
        let mut headings = Vec::<(usize, u8, String)>::new();
        let mut open_heading = None;
        let mut implicit_paragraph = None;
        for (event, range) in parser.into_offset_iter() {
            if range.start > range.end
                || range.end > source.len()
                || !source.is_char_boundary(range.start)
                || !source.is_char_boundary(range.end)
            {
                return Err(ParseError::InvalidParserSpan);
            }
            match event {
                Event::Start(tag) => {
                    if let Some(kind) = block_kind(&tag) {
                        implicit_paragraph = None;
                        if open_blocks.len() > MAX_BLOCK_DEPTH {
                            return Err(ParseError::TooDeep {
                                limit: MAX_BLOCK_DEPTH,
                            });
                        }
                        let id = blocks.len();
                        blocks.push(Block {
                            id,
                            parent: open_blocks.last().copied(),
                            kind,
                            range: block_source_range(&source, range),
                        });
                        if let Tag::Heading { level, .. } = tag
                            && open_blocks.last() == Some(&0)
                        {
                            headings.push((id, level as u8, String::new()));
                            open_heading = Some(headings.len() - 1);
                        }
                        open_blocks.push(id);
                        tag_frames.push(Some(id));
                    } else {
                        extend_tight_paragraph(
                            &source,
                            &mut blocks,
                            &open_blocks,
                            &mut implicit_paragraph,
                            range,
                        );
                        tag_frames.push(None);
                    }
                }
                Event::End(_) => {
                    let frame = tag_frames.pop().ok_or(ParseError::InvalidParserSpan)?;
                    if let Some(id) = frame {
                        implicit_paragraph = None;
                        if open_blocks.pop() != Some(id) {
                            return Err(ParseError::InvalidParserSpan);
                        }
                        if blocks[id].kind == BlockKind::Heading {
                            open_heading = None;
                        }
                    }
                }
                Event::Rule => {
                    implicit_paragraph = None;
                    let id = blocks.len();
                    blocks.push(Block {
                        id,
                        parent: open_blocks.last().copied(),
                        kind: BlockKind::ThematicBreak,
                        range: block_source_range(&source, range),
                    });
                }
                Event::Text(text) | Event::Code(text) => {
                    extend_tight_paragraph(
                        &source,
                        &mut blocks,
                        &open_blocks,
                        &mut implicit_paragraph,
                        range,
                    );
                    if let Some(index) = open_heading {
                        headings[index].2.push_str(&text);
                    }
                }
                Event::SoftBreak | Event::HardBreak => {
                    extend_tight_paragraph(
                        &source,
                        &mut blocks,
                        &open_blocks,
                        &mut implicit_paragraph,
                        range,
                    );
                    if let Some(index) = open_heading {
                        headings[index].2.push(' ');
                    }
                }
                Event::InlineHtml(_) => {
                    extend_tight_paragraph(
                        &source,
                        &mut blocks,
                        &open_blocks,
                        &mut implicit_paragraph,
                        range,
                    );
                }
                _ => {}
            }
        }
        if !tag_frames.is_empty() || open_blocks != [0] {
            return Err(ParseError::InvalidParserSpan);
        }

        let mut references = Vec::with_capacity(refs.len());
        let mut by_start = (0..blocks.len()).collect::<Vec<_>>();
        by_start.sort_by_key(|&id| (blocks[id].range.start, Reverse(blocks[id].range.end)));
        let mut next_block = 0;
        let mut enclosing = BinaryHeap::new();
        for (label, destination, title, range) in refs {
            let range = block_source_range(&source, range);
            while next_block < by_start.len()
                && blocks[by_start[next_block]].range.start <= range.start
            {
                let id = by_start[next_block];
                enclosing.push(Reverse((blocks[id].range.len(), usize::MAX - id)));
                next_block += 1;
            }
            // Definitions are visited in source order. Once a preceding block
            // cannot contain the current definition, it cannot contain a later
            // non-overlapping definition either. Avoid O(references * blocks).
            while enclosing.peek().is_some_and(|Reverse((_, inverse_id))| {
                blocks[usize::MAX - inverse_id].range.end < range.end
            }) {
                enclosing.pop();
            }
            let parent = enclosing
                .peek()
                .map_or(0, |Reverse((_, inverse_id))| usize::MAX - inverse_id);
            let id = blocks.len();
            blocks.push(Block {
                id,
                parent: Some(parent),
                kind: BlockKind::ReferenceDefinition,
                range: range.clone(),
            });
            references.push(ReferenceDefinition {
                label,
                destination,
                title,
                range,
                block: id,
            });
        }

        let mut sections = Vec::<Section>::new();
        let mut section_stack = Vec::<usize>::new();
        for (heading, level, title) in headings {
            while section_stack
                .last()
                .is_some_and(|&i| sections[i].level >= level)
            {
                if let Some(index) = section_stack.pop() {
                    sections[index].range.end = blocks[heading].range.start;
                }
            }
            let parent = section_stack.last().map(|&i| sections[i].heading);
            sections.push(Section {
                heading,
                parent,
                level,
                title,
                range: blocks[heading].range.start..source.len(),
            });
            section_stack.push(sections.len() - 1);
        }
        let preamble = 0..sections.first().map_or(source.len(), |s| s.range.start);
        let partitions = make_partitions(&source, &blocks)?;
        Ok(Self {
            source,
            blocks,
            sections,
            references,
            partitions,
            preamble,
        })
    }

    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn source_arc(&self) -> Arc<str> {
        Arc::clone(&self.source)
    }
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }
    pub fn references(&self) -> &[ReferenceDefinition] {
        &self.references
    }
    pub fn preamble(&self) -> Range<usize> {
        self.preamble.clone()
    }
    pub fn coverage(&self) -> &[SourceSegment] {
        &self.partitions[0]
    }
    pub fn children_coverage(&self, block: usize) -> Option<&[SourceSegment]> {
        self.partitions.get(block).map(Vec::as_slice)
    }
    pub fn read(&self, range: Range<usize>) -> Result<&str, ParseError> {
        validate_range(&self.source, &range)?;
        Ok(&self.source[range])
    }

    /// Semantic HTML is for comparison/inspection, never source serialization.
    /// Raw HTML is not sanitized; do not display it in an untrusted web context.
    pub fn render_html(&self) -> String {
        let mut output = String::new();
        html::push_html(&mut output, Parser::new_ext(&self.source, Options::empty()));
        output
    }
}

// Tight list paragraphs are omitted by pulldown-cmark's event iterator because
// they emit no HTML <p> wrapper. Materialize their contiguous inline source span
// so the SMD block view does not silently omit an otherwise addressable paragraph.
fn extend_tight_paragraph(
    source: &str,
    blocks: &mut Vec<Block>,
    open_blocks: &[usize],
    implicit: &mut Option<usize>,
    range: Range<usize>,
) {
    let Some(&parent) = open_blocks.last() else {
        return;
    };
    if blocks[parent].kind != BlockKind::ListItem {
        return;
    }
    let range = block_source_range(source, range);
    if let Some(id) = *implicit {
        blocks[id].range.end = blocks[id].range.end.max(range.end);
    } else {
        let id = blocks.len();
        blocks.push(Block {
            id,
            parent: Some(parent),
            kind: BlockKind::Paragraph,
            range,
        });
        *implicit = Some(id);
    }
}

fn block_kind(tag: &Tag<'_>) -> Option<BlockKind> {
    Some(match tag {
        Tag::Paragraph => BlockKind::Paragraph,
        Tag::Heading { .. } => BlockKind::Heading,
        Tag::CodeBlock(_) => BlockKind::CodeBlock,
        Tag::List(_) => BlockKind::List,
        Tag::Item => BlockKind::ListItem,
        Tag::BlockQuote(_) => BlockKind::Quote,
        Tag::HtmlBlock => BlockKind::HtmlBlock,
        _ => return None,
    })
}

fn block_source_range(source: &str, mut range: Range<usize>) -> Range<usize> {
    // Upstream offsets may start on the LF half of a preceding CRLF in
    // tab-indented nested containers. Move inward, leaving the entire separator
    // in the parent's gap, rather than exporting an unreadable split boundary.
    if range.start > 0
        && source.as_bytes().get(range.start - 1) == Some(&b'\r')
        && source.as_bytes().get(range.start) == Some(&b'\n')
    {
        range.start += 1;
        range.end = range.end.max(range.start);
    }
    if source.as_bytes().get(range.end.wrapping_sub(1)) == Some(&b'\n') && range.end > range.start {
        range.end -= 1;
        if source.as_bytes().get(range.end.wrapping_sub(1)) == Some(&b'\r')
            && range.end > range.start
        {
            range.end -= 1;
        }
    } else if source.as_bytes().get(range.end.wrapping_sub(1)) == Some(&b'\r')
        && range.end > range.start
    {
        range.end -= 1;
    }
    range
}

fn validate_range(source: &str, range: &Range<usize>) -> Result<(), ParseError> {
    if range.start > range.end || range.end > source.len() {
        return Err(ParseError::InvalidRange {
            start: range.start,
            end: range.end,
        });
    }
    for offset in [range.start, range.end] {
        if !source.is_char_boundary(offset) {
            return Err(ParseError::SplitUtf8 { offset });
        }
        if offset > 0
            && source.as_bytes().get(offset - 1) == Some(&b'\r')
            && source.as_bytes().get(offset) == Some(&b'\n')
        {
            return Err(ParseError::SplitCrLf { offset });
        }
    }
    Ok(())
}

fn make_partitions(source: &str, blocks: &[Block]) -> Result<Vec<Vec<SourceSegment>>, ParseError> {
    for block in blocks {
        validate_range(source, &block.range)?;
    }
    let mut children = vec![Vec::<usize>::new(); blocks.len()];
    for block in blocks.iter().skip(1) {
        let parent = block.parent.ok_or(ParseError::InvalidParserSpan)?;
        if parent >= blocks.len() {
            return Err(ParseError::InvalidParserSpan);
        }
        children[parent].push(block.id);
    }
    let mut result = Vec::with_capacity(blocks.len());
    for block in blocks {
        let mut cursor = block.range.start;
        let mut parts = Vec::new();
        children[block.id].sort_by_key(|&i| (blocks[i].range.start, blocks[i].range.end));
        for &child in &children[block.id] {
            let range = blocks[child].range.clone();
            if range.start < cursor || range.end > block.range.end {
                return Err(ParseError::InvalidParserSpan);
            }
            if cursor < range.start {
                parts.push(gap_segment(source, cursor..range.start));
            }
            if !range.is_empty() {
                parts.push(SourceSegment {
                    range: range.clone(),
                    kind: SegmentKind::Block,
                    block: Some(child),
                });
            }
            cursor = range.end;
        }
        if cursor < block.range.end {
            parts.push(gap_segment(source, cursor..block.range.end));
        }
        result.push(parts);
    }
    Ok(result)
}

fn gap_segment(source: &str, range: Range<usize>) -> SourceSegment {
    let text = &source[range.clone()];
    let kind = if text.chars().all(char::is_whitespace) {
        SegmentKind::Trivia
    } else {
        SegmentKind::Opaque
    };
    SourceSegment {
        range,
        kind,
        block: None,
    }
}
