//! Where a declaration ends. Brace languages use one index per file, Python uses
//! indentation; both do a bounded amount of work however the file is written.

/// Bytes read past a declaration to find the brace that opens its body.
const MAX_SIGNATURE_BYTES: usize = 4096;
/// Bytes read for all the signatures of one file.
const SIGNATURE_BUDGET: usize = 8 * 1024 * 1024;
/// Lines visited for all the Python blocks of one file.
const PYTHON_BLOCK_BUDGET: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// Last line of the declaration, 1-based.
    At(usize),
    /// There is no body: the declaration ends on this line.
    NoBody(usize),
    /// The body opens and never closes.
    Unclosed,
}

/// How a declaration without a body ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    /// At a `;`, or where the body opens, on any line (Rust, TS, JS).
    Free,
    /// At the end of the line: Go opens a body on the line that ends the signature.
    OneLine,
}

/// Every brace of a file with its partner, computed in one pass.
pub struct BraceIndex {
    text: Vec<u8>,
    /// Offset in `text` of the first byte of each line.
    line_starts: Vec<usize>,
    /// `(open, close)` offsets, in order of `open`; `close` is `usize::MAX` without one.
    pairs: Vec<(usize, usize)>,
    /// The pair around the start of each line, `u32::MAX` without one.
    around: Vec<u32>,
    budget: usize,
}

/// The value of `const name = ...` when it is a function.
pub struct FunctionValue {
    /// Offset of its body: after the `=>`, or at the parameters of `function (`.
    body: usize,
    arrow: bool,
}

impl BraceIndex {
    pub fn new(lines: &[&str]) -> Self {
        let mut text = Vec::with_capacity(lines.iter().map(|l| l.len() + 1).sum());
        let mut line_starts = Vec::with_capacity(lines.len());
        for line in lines {
            line_starts.push(text.len());
            text.extend_from_slice(line.as_bytes());
            text.push(b'\n');
        }
        let mut pairs = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let mut around = vec![u32::MAX];
        for (pos, b) in text.iter().enumerate() {
            if *b == b'{' {
                open.push(pairs.len());
                pairs.push((pos, usize::MAX));
            } else if *b == b'}' {
                if let Some(i) = open.pop() {
                    let pair: &mut (usize, usize) = &mut pairs[i];
                    pair.1 = pos;
                }
            } else if *b == b'\n' {
                // A file has 2 MB: its braces fit in `u32`.
                around.push(open.last().map_or(u32::MAX, |&i| i as u32));
            }
        }
        BraceIndex {
            text,
            line_starts,
            pairs,
            around,
            budget: SIGNATURE_BUDGET,
        }
    }

    /// True when a signature was not read to its end because the file used up its budget.
    pub fn exhausted(&self) -> bool {
        self.budget == 0
    }

    fn line_of(&self, pos: usize) -> usize {
        self.line_starts.partition_point(|&s| s <= pos)
    }

    /// First and last line of the innermost block around the start of `line` (1-based).
    pub fn block_around(&self, line: usize) -> Option<(usize, usize)> {
        let pair = *self.around.get(line.checked_sub(1)?)?;
        let &(open, close) = self.pairs.get(pair as usize)?;
        let last = if close == usize::MAX {
            usize::MAX
        } else {
            self.line_of(close)
        };
        Some((self.line_of(open), last))
    }

    fn close_of(&self, open: usize) -> usize {
        self.pairs
            .binary_search_by_key(&open, |p| p.0)
            .map_or(usize::MAX, |i| self.pairs[i].1)
    }

    /// End of the declaration that starts on line `idx` (0-based).
    pub fn end_of(&mut self, idx: usize, header: Header) -> BlockEnd {
        self.end_from(self.line_starts[idx], header)
    }

    fn end_from(&mut self, start: usize, header: Header) -> BlockEnd {
        let limit = self
            .text
            .len()
            .min(start + MAX_SIGNATURE_BYTES.min(self.budget));
        let mut depth = 0usize;
        let mut pos = start;
        let mut end = BlockEnd::At(self.line_of(start));
        while pos < limit {
            match self.text[pos] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b';' if depth == 0 => {
                    end = BlockEnd::NoBody(self.line_of(pos));
                    break;
                }
                b'\n' if depth == 0 && header == Header::OneLine => {
                    end = BlockEnd::NoBody(self.line_of(pos));
                    break;
                }
                b'{' if depth == 0 => {
                    let close = self.close_of(pos);
                    if close == usize::MAX {
                        end = BlockEnd::Unclosed;
                        break;
                    }
                    // `function f(): { a: number } {` and `func f() interface{} {`: the
                    // first pair is a type, the body follows on the same line.
                    if self.type_goes_on(close) {
                        pos = close + 1;
                        continue;
                    }
                    end = BlockEnd::At(self.line_of(close));
                    break;
                }
                // The enclosing block ends before any body: a declaration without one.
                b'}' if depth == 0 => {
                    end = BlockEnd::NoBody(self.line_of(start));
                    break;
                }
                _ => {}
            }
            pos += 1;
        }
        self.budget -= self.budget.min(pos.min(limit).saturating_sub(start));
        end
    }

    fn type_goes_on(&self, close: usize) -> bool {
        self.text[close + 1..]
            .iter()
            .take(64)
            .find(|b| **b != b' ')
            .is_some_and(|b| matches!(b, b'{' | b'>' | b'|' | b'&' | b'['))
    }

    /// The function that a declaration gives to the name that ends at column `col` of line
    /// `idx`: an arrow function, `function (...)`, or one of them as the first argument of
    /// a call such as `useCallback(`. Its parameters and types may take several lines.
    pub fn function_value(&mut self, idx: usize, col: usize) -> Option<FunctionValue> {
        let start = self.line_starts[idx] + col;
        let limit = self
            .text
            .len()
            .min(start + MAX_SIGNATURE_BYTES.min(self.budget));
        let mut reader = Reader {
            text: &self.text[..limit],
            pos: start,
        };
        let value = reader.value();
        let read = reader.pos.min(limit).saturating_sub(start);
        self.budget -= self.budget.min(read);
        value
    }

    /// Where the function of `function_value` ends, and the column where its body begins
    /// when that is on line `idx`.
    pub fn value_end(&mut self, idx: usize, value: &FunctionValue) -> (BlockEnd, usize) {
        let end = if value.arrow {
            self.arrow_end_from(value.body)
        } else {
            self.end_from(value.body, Header::Free)
        };
        let next_line = self.line_starts.get(idx + 1).copied();
        let here = next_line.map_or(true, |next| value.body < next);
        let col = if here && value.arrow {
            value.body - self.line_starts[idx]
        } else {
            usize::MAX
        };
        (end, col)
    }

    /// End of an arrow function whose `=>` is on line `idx`: its block, or the line where
    /// the parentheses of its expression are closed again.
    pub fn arrow_end(&mut self, idx: usize) -> BlockEnd {
        let start = self.line_starts[idx];
        let line_end = self
            .line_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(self.text.len());
        let arrow = self.text[start..line_end]
            .windows(2)
            .position(|w| w == b"=>")
            .map_or(start, |p| start + p + 2);
        self.arrow_end_from(arrow)
    }

    fn arrow_end_from(&mut self, arrow: usize) -> BlockEnd {
        let limit = self
            .text
            .len()
            .min(arrow + MAX_SIGNATURE_BYTES.min(self.budget));
        let mut depth = 0usize;
        let mut pos = arrow;
        let mut seen = false;
        let mut end = BlockEnd::At(self.line_of(arrow));
        while pos < limit {
            match self.text[pos] {
                b'{' => {
                    let close = self.close_of(pos);
                    if close == usize::MAX {
                        end = BlockEnd::Unclosed;
                        break;
                    }
                    if !seen {
                        end = BlockEnd::At(self.line_of(close));
                        break;
                    }
                    pos = close;
                }
                b'(' | b'[' => {
                    depth += 1;
                    seen = true;
                }
                b')' | b']' => depth = depth.saturating_sub(1),
                b';' if depth == 0 => {
                    end = BlockEnd::At(self.line_of(pos));
                    break;
                }
                b'\n' if depth == 0 && seen => {
                    end = BlockEnd::At(self.line_of(pos));
                    break;
                }
                b' ' | b'\t' | b'\r' | b'\n' => {}
                _ => seen = true,
            }
            pos += 1;
        }
        self.budget -= self.budget.min(pos.min(limit).saturating_sub(arrow));
        end
    }
}

/// Reads the head of a JavaScript function. It stops where the text stops.
struct Reader<'t> {
    text: &'t [u8],
    pos: usize,
}

impl Reader<'_> {
    fn peek(&self) -> u8 {
        self.text.get(self.pos).copied().unwrap_or(0)
    }

    fn skip_blank(&mut self) {
        while self.peek().is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn at_arrow(&self) -> bool {
        self.text[self.pos.min(self.text.len())..].starts_with(b"=>")
    }

    fn word(&mut self) -> &[u8] {
        let from = self.pos;
        let part = |b: u8| b.is_ascii_alphanumeric() || b"_$.".contains(&b);
        while part(self.peek()) {
            self.pos += 1;
        }
        &self.text[from..self.pos]
    }

    /// Goes on to the first place, outside brackets, where `stop` holds. False at a `;`
    /// or where a bracket closes that was not opened here.
    fn seek(&mut self, stop: impl Fn(&Self) -> bool) -> bool {
        let mut depth = 0usize;
        while self.pos < self.text.len() {
            if depth == 0 && stop(self) {
                return true;
            }
            if self.at_arrow() {
                self.pos += 2;
                continue;
            }
            match self.peek() {
                b'(' | b'[' | b'{' | b'<' => depth += 1,
                b')' | b']' | b'}' | b'>' if depth == 0 => return false,
                b')' | b']' | b'}' | b'>' => depth -= 1,
                b';' if depth == 0 => return false,
                _ => {}
            }
            self.pos += 1;
        }
        false
    }

    /// Skips the bracket that opens here, with what is in it. `<` and `>` count only for
    /// a list of types: elsewhere they compare.
    fn skip_brackets(&mut self) -> bool {
        let types = self.peek() == b'<';
        let mut depth = 0usize;
        while self.pos < self.text.len() {
            if self.at_arrow() {
                self.pos += 2;
                continue;
            }
            match self.peek() {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b'<' if types => depth += 1,
                b'>' if types => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.pos += 1;
            if depth == 0 {
                return true;
            }
        }
        false
    }

    /// `[: Type] = value`, from the end of the name.
    fn value(&mut self) -> Option<FunctionValue> {
        self.skip_blank();
        if matches!(self.peek(), b':' | b'!') {
            self.pos += 1;
            if !self.seek(|r| r.peek() == b'=' && !r.at_arrow()) {
                return None;
            }
        }
        if self.peek() != b'=' {
            return None;
        }
        self.pos += 1;
        // A function may be wrapped: `memo(forwardRef((props) => ...))`.
        for _ in 0..3 {
            self.skip_blank();
            let mut word = self.word().to_vec();
            if word == b"async" {
                self.skip_blank();
                word = self.word().to_vec();
            }
            if word == b"function" {
                let body = self.pos;
                return Some(FunctionValue { body, arrow: false });
            }
            self.skip_blank();
            if word.is_empty() {
                if self.peek() == b'<' && !self.skip_brackets() {
                    return None;
                }
                self.skip_blank();
                if self.peek() != b'(' || !self.skip_brackets() {
                    return None;
                }
                self.skip_blank();
                if self.peek() == b':' {
                    self.pos += 1;
                    // The type may be a function too, in brackets.
                    if !self.seek(Self::at_arrow) {
                        return None;
                    }
                }
            }
            if self.at_arrow() {
                let body = self.pos + 2;
                return Some(FunctionValue { body, arrow: true });
            }
            let called = !word.contains(&b'.') || word.starts_with(b"React.");
            if word.is_empty() || !called || matches!(&word[..], b"await" | b"new" | b"typeof") {
                return None;
            }
            if self.peek() == b'<' && !self.skip_brackets() {
                return None;
            }
            if self.peek() != b'(' {
                return None;
            }
            self.pos += 1;
        }
        None
    }
}

/// What the block search needs to know about one Python line.
struct PyLine {
    indent: usize,
    blank: bool,
    closes: bool,
    /// Net change of the bracket depth, and the lowest point reached on the way.
    delta: i32,
    low: i32,
}

pub struct PythonBlocks {
    lines: Vec<PyLine>,
    budget: usize,
}

impl PythonBlocks {
    pub fn new(lines: &[&str]) -> Self {
        let lines = lines
            .iter()
            .map(|line| {
                let trimmed = line.trim();
                let (mut delta, mut low) = (0i32, 0i32);
                for b in trimmed.bytes() {
                    match b {
                        b'(' | b'[' | b'{' => delta += 1,
                        b')' | b']' | b'}' => {
                            delta -= 1;
                            low = low.min(delta);
                        }
                        _ => {}
                    }
                }
                PyLine {
                    indent: line.chars().take_while(|c| c.is_whitespace()).count(),
                    blank: trimmed.is_empty(),
                    closes: trimmed.starts_with([')', ']', '}']),
                    delta,
                    low,
                }
            })
            .collect();
        PythonBlocks {
            lines,
            budget: PYTHON_BLOCK_BUDGET,
        }
    }

    pub fn exhausted(&self) -> bool {
        self.budget == 0
    }

    /// Last line (1-based) of the block opened on line `idx` (0-based). Once the file has
    /// used up its budget a block is its first line.
    pub fn end_of(&mut self, idx: usize) -> usize {
        // Extra closing brackets never push the depth below zero.
        let step = |depth: i32, l: &PyLine| depth + l.delta - (depth + l.low).min(0);
        let base = self.lines[idx].indent;
        let mut depth = step(0, &self.lines[idx]);
        let mut last = idx + 1;
        for (i, line) in self.lines.iter().enumerate().skip(idx + 1) {
            if self.budget == 0 {
                return idx + 1;
            }
            self.budget -= 1;
            if line.blank {
                continue;
            }
            let continuation = depth > 0 || line.closes;
            depth = step(depth, line);
            if !continuation && line.indent <= base {
                break;
            }
            last = i + 1;
        }
        last
    }
}
