//! 编辑器快照与选区纯函数（设计稿：buffers / lines / symbols 模式的当前编辑器数据源）。
//!
//! `snapshot` 经 `Invocation` 取当前焦点编辑器的路径、选区与文档全文，
//! 供会话建会话时一次性取样（后续模式计算不再触宿主）；`word_at` /
//! `selection_text` 是脱宿主纯函数，供预填查询（光标词）与选区摘要用。

use openidea_plugin::{Error, Invocation, Range};

/// 焦点编辑器的一次性快照（建会话时取样，模式计算全程复用）。
pub struct EditorSnapshot {
    /// 编辑器文件的绝对路径（`TextEditor::path`）。
    pub path: String,
    /// 相对项目根的展示路径（根外退回绝对路径）。
    pub rel: String,
    /// 快照时的文档全文（`TextEditor::document`）。
    pub text: String,
    /// 首个选区（`None`：编辑器无选区信息）；行列 0-based、列 UTF-16。
    pub caret: Option<Range>,
    /// 首个选区的选中文本摘要（非空选区才有；空选区 / 无选区为 `None`）。
    pub selection: Option<String>,
}

/// 快照失败的分类：调用方据此生成中文错误文案。
pub enum SnapErr {
    /// 调用上下文没有焦点编辑器（如弹窗聚焦时）。
    NoEditor,
    /// 宿主拒绝（能力未授权，`Error::Denied` 的能力名）。
    Denied(String),
    /// 其他宿主错误原样透传。
    Other(Error),
}

/// 对当前焦点编辑器取样一份快照。
/// - `inv`: 命令调用的上下文（取焦点编辑器）
/// - `root`: 项目根（算展示用相对路径）
/// - 返回：快照；无编辑器 → [`SnapErr::NoEditor`]，宿主 `Error::Denied`
///   → [`SnapErr::Denied`]，其余错误 → [`SnapErr::Other`]
pub fn snapshot(inv: &Invocation, root: &str) -> Result<EditorSnapshot, SnapErr> {
    // 弹窗聚焦等场景无焦点编辑器：不算故障，调用方降级（不预填）
    let Some(editor) = inv.editor() else {
        return Err(SnapErr::NoEditor);
    };
    // path 无需能力；selections / document 需要 editor.read，按错误分类透传
    let path = editor.path();
    let selections = editor.selections().map_err(classify)?;
    let document = editor.document().map_err(classify)?;
    // 首个选区记为 caret；非空选区（start != end）再取选中文本摘要
    let (caret, selection) = match selections.first() {
        Some(&r) if r.start != r.end => (Some(r), Some(selection_text(&document.text, r))),
        Some(&r) => (Some(r), None),
        None => (None, None),
    };
    Ok(EditorSnapshot {
        rel: crate::search::rel_to_root(&path, root).unwrap_or(&path).to_string(),
        path,
        text: document.text,
        caret,
        selection,
    })
}

/// `Error::Denied(c)` 单独分类（调用方给授权指引），其余原样包进 [`SnapErr::Other`]。
fn classify(e: Error) -> SnapErr {
    match e {
        Error::Denied(c) => SnapErr::Denied(c),
        other => SnapErr::Other(other),
    }
}

/// 光标处取整词（预填查询用，Telescope 光标词语义）。
/// - `text`: 文档全文
/// - `caret`: 光标位置（用 `start`；行列 0-based、列 UTF-16）
/// - 返回：整词文本；光标落在空白 / 标点上或行号越界时 `None`
///
/// 规则：从光标起点向两侧扩展词字符（`is_alphanumeric || '_'`）。左右都
/// 非词字符 → `None`（空白 / 标点）；只有左侧是词字符（词尾）→ 向左取词；
/// 只有右侧是词字符（词首）→ 向右取词；两侧都是（词中）→ 取整词。落点在
/// UTF-16 代理对（emoji）中间时钳到该字符起点。
pub fn word_at(text: &str, caret: Range) -> Option<String> {
    let at = utf16_pos_to_byte(text, caret.start.line, caret.start.character)?;
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    // 向左扩展：从 at 前一个字符往回取连续词字符；一个都没有 → start = at
    let start = text[..at].char_indices().rev().take_while(|&(_, c)| is_word(c)).last().map_or(at, |(i, _)| i);
    // 向右扩展：从 at 起取连续词字符；一个都没有 → end = at
    let end =
        text[at..].char_indices().take_while(|&(_, c)| is_word(c)).last().map_or(at, |(i, c)| at + i + c.len_utf8());
    (start < end).then(|| text[start..end].to_string())
}

/// 选区文本摘要：截取范围后按行拆分、每行 trim、丢弃空行、以单个空格连接。
/// - `text`: 文档全文
/// - `range`: 选区（行列 0-based、列 UTF-16；end 在 start 前时自动交换）
/// - 返回：摘要；任一端行号越界返回空串
pub fn selection_text(text: &str, range: Range) -> String {
    let Some(start) = utf16_pos_to_byte(text, range.start.line, range.start.character) else {
        return String::new();
    };
    let Some(end) = utf16_pos_to_byte(text, range.end.line, range.end.character) else {
        return String::new();
    };
    // 反向选区（end < start）统一成正区间
    let (start, end) = (start.min(end), end.max(start));
    text[start..end].lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ")
}

/// 行列（0-based、列 UTF-16）→ 字节偏移；行号越界返回 `None`，列超行尾
/// 钳到行尾、落在代理对（emoji 等）中间钳到该字符起点——保证返回值总是
/// 落在字符边界上（与 SDK `text::offset` 的 clamp 思路一致）。
fn utf16_pos_to_byte(text: &str, line: u32, character: u32) -> Option<usize> {
    // 逐行推进找行起点；行号越界（找不到足够的换行）→ None
    let mut line_start = 0;
    for _ in 0..line {
        line_start += text[line_start..].find('\n')? + 1;
    }
    let line_end = text[line_start..].find('\n').map_or(text.len(), |i| line_start + i);
    // 行内按字符累计 UTF-16 宽度：列落在字符中间 → 该字符起点；恰好等于
    // 累计值 → 该字符终点；超出 → 行尾
    let mut units = 0u32;
    for (i, ch) in text[line_start..line_end].char_indices() {
        let width = ch.len_utf16() as u32;
        if units + width > character {
            return Some(line_start + i);
        }
        units += width;
        if units == character {
            return Some(line_start + i + ch.len_utf8());
        }
    }
    Some(line_end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::Position;

    /// 同行单点 caret（start == end）。
    fn caret(line: u32, character: u32) -> Range {
        Range::new(Position::new(line, character), Position::new(line, character))
    }

    #[test]
    fn word_at_takes_whole_word_in_middle() {
        // 词中：向两侧扩展到词边界
        assert_eq!(word_at("foo bar", caret(0, 1)), Some("foo".into()));
        assert_eq!(word_at("foo bar", caret(0, 5)), Some("bar".into()));
        assert_eq!(word_at("foo_bar baz", caret(0, 5)), Some("foo_bar".into()), "下划线算词字符");
    }

    #[test]
    fn word_at_end_of_word_takes_left() {
        // 词尾（起点左侧是词字符、右侧不是）→ 向左取词
        assert_eq!(word_at("foo bar", caret(0, 3)), Some("foo".into()));
        assert_eq!(word_at("foo", caret(0, 3)), Some("foo".into()), "文末词尾");
        assert_eq!(word_at("a.b", caret(0, 1)), Some("a".into()), "标点右侧也视为词尾");
    }

    #[test]
    fn word_at_start_of_word_takes_right() {
        // 词首（左侧非词字符、右侧词字符）→ 向右取词
        assert_eq!(word_at("foo bar", caret(0, 4)), Some("bar".into()));
        assert_eq!(word_at("foo", caret(0, 0)), Some("foo".into()), "行首词首");
        assert_eq!(word_at("a  b", caret(0, 3)), Some("b".into()), "空格后的词首");
    }

    #[test]
    fn word_at_on_whitespace_or_punct_returns_none() {
        // 光标落在空白 / 标点上（两侧都不是词字符）→ None
        assert_eq!(word_at("a  b", caret(0, 2)), None, "两个空格之间");
        assert_eq!(word_at("a..b", caret(0, 2)), None, "两个标点之间");
        assert_eq!(word_at("...", caret(0, 1)), None, "连续标点");
        assert_eq!(word_at("", caret(0, 0)), None, "空文本");
        assert_eq!(word_at("\n", caret(1, 0)), None, "空行");
    }

    #[test]
    fn word_at_handles_cjk_and_emoji() {
        // 中文是词字符（is_alphanumeric）
        assert_eq!(word_at("中文变量", caret(0, 2)), Some("中文变量".into()));
        assert_eq!(word_at("中文 x", caret(0, 2)), Some("中文".into()), "中文词尾（第 2 列在文与空格之间）");
        assert_eq!(word_at("中文 x", caret(0, 3)), Some("x".into()), "第 3 列已是 x 的词首");
        // emoji 相邻（非词字符）：光标在 emoji 与词的边界 → 取词；emoji 的
        // UTF-16 代理对中间按字符起点钳制
        assert_eq!(word_at("foo😀bar", caret(0, 3)), Some("foo".into()), "emoji 前词尾");
        assert_eq!(word_at("foo😀bar", caret(0, 5)), Some("bar".into()), "emoji 后词首");
        assert_eq!(word_at("foo😀bar", caret(0, 4)), Some("foo".into()), "落 emoji 代理对中间钳到词尾语义");
    }

    #[test]
    fn word_at_out_of_range_line_returns_none() {
        assert_eq!(word_at("foo", caret(5, 0)), None, "行号越界");
    }

    #[test]
    fn selection_text_single_line_trims() {
        // 单行：范围两端截取后 trim（行内空白按任务定义保留）
        let text = "  hello world  ";
        assert_eq!(selection_text(text, Range::new(Position::new(0, 2), Position::new(0, 13))), "hello world");
    }

    #[test]
    fn selection_text_multiline_joins_and_drops_empty() {
        // 多行：按行拆、逐行 trim、丢空行、单空格连接
        let text = "foo\n  bar  \n\n   \nbaz";
        assert_eq!(selection_text(text, Range::new(Position::new(0, 0), Position::new(4, 3))), "foo bar baz");
    }

    #[test]
    fn selection_text_all_blank_is_empty() {
        assert_eq!(selection_text("\n  \n\t", Range::new(Position::new(0, 0), Position::new(2, 1))), "");
        assert_eq!(selection_text("abc", Range::new(Position::new(3, 0), Position::new(4, 0))), "", "行越界回空串");
    }
}
