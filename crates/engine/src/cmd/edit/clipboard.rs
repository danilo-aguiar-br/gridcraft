use super::cell::input_to_cell;
use super::paste_special::paste_special;
use super::{
    Cell, CellRef, Clipboard, EngineError, Json, RangeRef, Result, Session, Value, bad, bool_param, cell_param_on, edit, json, ok, str_param,
    target_ranges, target_sheet,
};

// ---------------------------------------------------------------- clipboard

fn trim_clipboard_range(sh: &gridcraft_model::Sheet, range: RangeRef) -> RangeRef {
    if range.is_full_cols() || range.is_full_rows() {
        let used = sh.used_range().unwrap_or(RangeRef::cell(range.start));
        range.intersection(&used.union(&RangeRef::cell(range.start))).unwrap_or(range)
    } else {
        range
    }
}

fn copy_impl(s: &mut Session, p: &Json, cut: bool) -> Result<Json> {
    let multiple = || EngineError::Other("This action won't work on multiple selections.".into());
    let sheet = target_sheet(s, p)?;
    let ranges = target_ranges(s, p)?;
    if ranges.len() > 1 && cut {
        return Err(multiple());
    }
    // The selection as made (untrimmed), for Insert Copied Cells.
    let mut selected = ranges.first().copied().unwrap_or_default();
    let d = s.doc()?;
    let Some(sh) = d.wb.sheet(sheet) else { return Err(EngineError::NoDocument) };
    let (wb, range, areas) = if ranges.len() > 1 {
        let areas: Vec<RangeRef> = ranges.iter().map(|r| trim_clipboard_range(sh, *r)).collect();
        let (wb, block) = slide_together(&d.wb, sheet, &areas).ok_or_else(multiple)?;
        (std::sync::Arc::new(wb), block, areas)
    } else {
        let range = trim_clipboard_range(sh, ranges.first().copied().unwrap_or_default());
        // A copied range with rows a filter hides takes only the rows showing: they are copied
        // like a multi-area selection stacked top to bottom (formulas as values), as in Excel.
        // A cut still takes every row.
        let hidden = if cut { Default::default() } else { super::filtered_rows(sh, range) };
        let visible = if hidden.is_empty() { Vec::new() } else { visible_row_runs(range, &hidden) };
        let any_visible = !visible.is_empty();
        let packed = match visible.as_slice() {
            [] => (d.wb.clone(), range, Vec::new()),
            [only] => (d.wb.clone(), *only, Vec::new()),
            _ => {
                let (wb, block) = slide_together(&d.wb, sheet, &visible).ok_or_else(multiple)?;
                (std::sync::Arc::new(wb), block, visible)
            }
        };
        // Whole rows copied with some hidden by a filter come as the block of rows showing, so
        // Insert Copied Cells makes room for those rows, not for the hidden ones too.
        if !hidden.is_empty() && any_visible && selected.is_full_rows() {
            selected = RangeRef::rows(packed.1.start.row, packed.1.end.row);
        }
        packed
    };
    let text = crate::display::range_text(&wb, sheet, range);
    // The HTML rendering is for the host clipboard (UI); it can reach 4 MB, so agents and
    // scripts get it only when they ask for it.
    let html = if p.get("html").and_then(Json::as_bool) == Some(true) { crate::io::range_html(&wb, sheet, range, &text) } else { None };
    let clip = Clipboard { wb, sheet, range, cut, doc_uid: d.uid, text: text.clone(), areas, selected, trust: d.trust };
    s.clipboard = Some(clip);
    let mut result = json!({"range": range.a1(), "text": text});
    if let Some(html) = html {
        result["html"] = Json::String(html);
    }
    Ok(result)
}

/// The runs of consecutive rows of `range` not in `hidden`, as ranges of `range`'s columns.
fn visible_row_runs(range: RangeRef, hidden: &std::collections::BTreeSet<u32>) -> Vec<RangeRef> {
    let mut runs = Vec::new();
    let mut start = None;
    for row in range.start.row..=range.end.row {
        match (hidden.contains(&row), start) {
            (false, None) => start = Some(row),
            (true, Some(first)) => {
                runs.push(RangeRef::new(CellRef::new(first, range.start.col), CellRef::new(row - 1, range.end.col)));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(first) = start {
        runs.push(RangeRef::new(CellRef::new(first, range.start.col), CellRef::new(range.end.row, range.end.col)));
    }
    runs
}

/// The validation rules of `src` cut into the areas of a packed block: one rule per area a rule
/// touches, over that area's part moved by the area's shift. `sorted` areas run in order.
fn pack_validations(src: &gridcraft_model::Sheet, sorted: &[RangeRef], shifts: &[(i64, i64)], across: bool) -> Vec<gridcraft_model::Validation> {
    let key = |c: CellRef| if across { c.col } else { c.row };
    let mut packed_rules = Vec::new();
    for dv in &src.validations {
        let Some(from) = dv.ranges.first().map(|r| r.start) else { continue };
        // The areas each of the rule's ranges touches lie side by side in the sorted list.
        let end_key = |a: &RangeRef| if across { a.end.col } else { a.end.row };
        let mut by_area: std::collections::BTreeMap<usize, Vec<RangeRef>> = Default::default();
        for r in &dv.ranges {
            let first = sorted.partition_point(|a| end_key(a) < key(r.start));
            for (i, a) in sorted.iter().enumerate().skip(first).take_while(|(_, a)| key(a.start) <= end_key(r)) {
                let (dr, dc) = shifts[i];
                let moved = r.intersection(a).and_then(|x| Some(RangeRef::new(x.start.offset(dr, dc)?, x.end.offset(dr, dc)?)));
                by_area.entry(i).or_default().extend(moved);
            }
        }
        for ranges in by_area.into_values() {
            let Some(to) = ranges.first().map(|r| r.start) else { continue };
            let mut rule = dv.clone();
            rule.f1 = super::super::data::move_rule_formula(&dv.f1, from, to);
            rule.f2 = dv.f2.as_ref().map(|f| super::super::data::move_rule_formula(f, from, to));
            rule.ranges = ranges;
            packed_rules.push(rule);
        }
    }
    packed_rules
}

/// Excel copies a multi-area selection only when the areas line up: all cover the same rows (they
/// slide together side by side, left to right) or all cover the same columns (stacked, top to
/// bottom), without overlapping. Returns a copy of the workbook whose sheet holds the areas packed
/// into one block at the first area's place, and that block. Formulas travel as their values, as
/// in Excel. `None` when the areas don't line up.
fn slide_together(wb: &gridcraft_model::Workbook, sheet: usize, areas: &[RangeRef]) -> Option<(gridcraft_model::Workbook, RangeRef)> {
    let first = *areas.first()?;
    let across = areas.iter().all(|a| a.start.row == first.start.row && a.end.row == first.end.row);
    let down = areas.iter().all(|a| a.start.col == first.start.col && a.end.col == first.end.col);
    let mut sorted = areas.to_vec();
    if across {
        sorted.sort_by_key(|a| a.start.col);
    } else if down {
        sorted.sort_by_key(|a| a.start.row);
    } else {
        return None;
    }
    if sorted.windows(2).any(|w| matches!(w, [a, b] if a.intersects(b))) {
        return None;
    }
    let anchor = sorted.first()?.start;
    let (h, w) = if across {
        (first.height(), sorted.iter().map(RangeRef::width).fold(0u32, u32::saturating_add))
    } else {
        (sorted.iter().map(RangeRef::height).fold(0u32, u32::saturating_add), first.width())
    };
    let block = RangeRef::new(anchor, anchor.offset(i64::from(h) - 1, i64::from(w) - 1)?);
    let src = wb.sheet(sheet)?;
    let mut out = wb.clone();
    let dst = out.sheet_mut(sheet)?;
    dst.take_cells(block);
    dst.spill.retain(|c, _| !block.contains(*c));
    dst.spill_ranges.retain(|c, _| !block.contains(*c));
    dst.comments.retain(|c, _| !block.contains(*c));
    dst.hyperlinks.retain(|c, _| !block.contains(*c));
    super::super::data::remove_validation_cells(&mut dst.validations, &[block]);
    dst.merges.retain(|m| !m.intersects(&block));
    if across {
        dst.cols.retain(|c, _| !(block.start.col..=block.end.col).contains(c));
    } else {
        dst.rows.retain(|r, _| !(block.start.row..=block.end.row).contains(r));
    }
    // Where each area lands: the shift of its cells, and its first row or column in the block.
    let key = |c: CellRef| if across { c.col } else { c.row };
    let mut next = if across { anchor.col } else { anchor.row };
    let mut shifts: Vec<(i64, i64)> = Vec::with_capacity(sorted.len());
    for a in &sorted {
        let to = i64::from(next);
        shifts.push(if across { (0, to - i64::from(a.start.col)) } else { (to - i64::from(a.start.row), 0) });
        next = next.saturating_add(if across { a.width() } else { a.height() });
    }
    // The areas never overlap and run in order, so the area holding a cell is found by search:
    // each map below is read once, whatever the number of areas.
    let area_of = |c: CellRef| -> Option<usize> {
        let i = sorted.partition_point(|a| key(a.start) <= key(c)).checked_sub(1)?;
        sorted.get(i)?.contains(c).then_some(i)
    };
    let moved = |c: CellRef| -> Option<CellRef> {
        let (dr, dc) = shifts[area_of(c)?];
        c.offset(dr, dc)
    };
    for (a, &(dr, dc)) in sorted.iter().zip(&shifts) {
        for (c, _) in src.cells.iter_range(*a) {
            let Some(to) = c.offset(dr, dc) else { continue };
            let style = src.cell(c).map(|x| x.style).unwrap_or_default();
            dst.set_cell(to, Cell { value: src.value(c), formula: None, style, py: None });
            if let Some(picture) = src.cell_pictures.get(&c) {
                dst.cell_pictures.insert(to, picture.clone());
            }
        }
    }
    for c in src.spill.keys().copied() {
        let Some(to) = moved(c) else { continue };
        let style = src.cell(c).map(|x| x.style).unwrap_or_default();
        dst.set_cell(to, Cell { value: src.value(c), formula: None, style, py: None });
        if let Some(picture) = src.cell_pictures.get(&c) {
            dst.cell_pictures.insert(to, picture.clone());
        }
    }
    // Links and validation rules follow their cells too, so a row the filter hides leaves its own
    // behind.
    for (c, link) in &src.hyperlinks {
        if let Some(to) = moved(*c) {
            dst.hyperlinks.insert(to, link.clone());
        }
    }
    let packed_rules = pack_validations(src, &sorted, &shifts, across);
    for (c, comment) in &src.comments {
        if let Some(to) = moved(*c) {
            dst.comments.insert(to, comment.clone());
        }
    }
    for m in &src.merges {
        let Some(i) = area_of(m.start).filter(|&i| sorted[i].contains_range(m)) else { continue };
        let (dr, dc) = shifts[i];
        if let (Some(s), Some(e)) = (m.start.offset(dr, dc), m.end.offset(dr, dc)) {
            dst.merges.push(RangeRef::new(s, e));
        }
    }
    // Column widths (side by side) or row heights and hidden rows (stacked) follow their cells.
    let mut next = if across { anchor.col } else { anchor.row };
    for a in &sorted {
        if across {
            for (c, info) in src.cols.range(a.start.col..=a.end.col) {
                dst.cols.insert(next.saturating_add(c.saturating_sub(a.start.col)), *info);
            }
        } else {
            for (r, info) in src.rows.range(a.start.row..=a.end.row) {
                dst.rows.insert(next.saturating_add(r.saturating_sub(a.start.row)), *info);
            }
        }
        next = next.saturating_add(if across { a.width() } else { a.height() });
    }
    dst.validations.extend(packed_rules);
    Some((out, block))
}

pub(super) fn copy(s: &mut Session, p: &Json) -> Result<Json> {
    copy_impl(s, p, false)
}

pub(super) fn copy_markdown(s: &mut Session, p: &Json) -> Result<Json> {
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let too_large = || EngineError::Other("The selection is too large to copy as Markdown.".into());
    let sheet = target_sheet(s, p)?;
    let ranges = target_ranges(s, p)?;
    let [range] = ranges.as_slice() else {
        return Err(EngineError::Other("Select one range to copy as Markdown.".into()));
    };
    let wb = &s.doc()?.wb;
    let Some(sh) = wb.sheet(sheet) else { return Err(EngineError::NoDocument) };
    let range = trim_clipboard_range(sh, *range);
    if crate::display::clipboard_range(range) != range {
        return Err(too_large());
    }

    let mut text = String::new();
    let mut rows = (range.start.row..=range.end.row).filter(|&row| !sh.is_row_hidden(row));
    let Some(header) = rows.next() else {
        return Err(EngineError::Other("The selection has no visible rows to copy.".into()));
    };
    for row in std::iter::once(header).chain(rows) {
        text.push('|');
        for col in range.start.col..=range.end.col {
            text.push(' ');
            let cell = crate::display::cell_text(wb, sh, CellRef::new(row, col));
            write_markdown_cell(&mut text, &cell);
            text.push_str(" |");
            if text.len() > MAX_BYTES {
                return Err(too_large());
            }
        }
        text.push('\n');
        if row == header {
            text.push('|');
            for _ in range.start.col..=range.end.col {
                text.push_str(" --- |");
            }
            text.push('\n');
        }
    }
    if text.len() > MAX_BYTES {
        return Err(too_large());
    }
    Ok(json!({"range": range.a1(), "text": text}))
}

fn write_markdown_cell(out: &mut String, text: &str) {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '\r' | '\n') {
            if c == '\r' {
                let _ = chars.next_if_eq(&'\n');
            }
            out.push_str("<br>");
        } else {
            // Cell text is literal, including characters Markdown would turn into inline markup.
            if matches!(c, '\\' | '|' | '*' | '_' | '`' | '~' | '[' | ']' | '<' | '>' | '&') {
                out.push('\\');
            }
            out.push(c);
        }
    }
}

pub(super) fn cut(s: &mut Session, p: &Json) -> Result<Json> {
    copy_impl(s, p, true)
}

pub(super) fn clear_clipboard(s: &mut Session, _: &Json) -> Result<Json> {
    s.clipboard = None;
    s.format_painter = None;
    ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum What {
    All,
    Formulas,
    Values,
    Formats,
    Comments,
    Validation,
    AllExceptBorders,
    ColumnWidths,
    FormulasAndNumberFormats,
    ValuesAndNumberFormats,
}

/// Match host CRLF and LF line endings without discarding carriage returns inside fields.
pub fn same_clipboard_text(a: &str, b: &str) -> bool {
    a.trim_end_matches(['\r', '\n']).lines().eq(b.trim_end_matches(['\r', '\n']).lines())
}

pub(super) fn external_text<'a>(s: &Session, p: &'a Json) -> Option<&'a str> {
    str_param(p, "text").filter(|text| s.clipboard.as_ref().is_none_or(|c| !same_clipboard_text(&c.text, text)))
}

pub(super) fn paste(s: &mut Session, p: &Json) -> Result<Json> {
    if let Some(text) = external_text(s, p) {
        return paste_text(s, p, text);
    }
    if s.clipboard.is_none() {
        return Err(EngineError::Other("Nothing to paste.".into()));
    }
    paste_special(s, &json!({"what": "all", "at": p.get("at").cloned().unwrap_or(Json::Null)}))
}

/// Drag and drop (dragging the selection's border): moves `range` so its top-left cell lands on
/// `to`, as Cut and Paste would. Like Excel, it asks before replacing cells that hold data or show a
/// spilled value (other than the moved cells themselves); run it again with `overwrite: true` to replace them. A
/// refused or failed move leaves the clipboard as it was.
pub(super) fn range_move(s: &mut Session, p: &Json) -> Result<Json> {
    let sheet = target_sheet(s, p)?;
    let to = cell_param_on(s, p, "to", sheet)?.ok_or_else(|| bad("range.move", "missing `to`"))?;
    let kept = s.clipboard.take();
    let moved = cut(s, p).and_then(|_| {
        let src = s.clipboard.as_ref().map(|c| c.range).unwrap_or_default();
        let dest = to.offset(i64::from(src.height()) - 1, i64::from(src.width()) - 1).map(|end| RangeRef::new(to, end));
        if bool_param(p, "overwrite") != Some(true)
            && let Some(dest) = dest
            && let Some(sh) = s.doc()?.wb.sheet(sheet)
            && (sh.cells.iter_range(dest).any(|(c, cell)| !src.contains(c) && cell.has_content())
                || sh.spill.range(dest.start..=dest.end).any(|(c, v)| dest.contains(*c) && !src.contains(*c) && *v != Value::Empty))
        {
            return Err(EngineError::Confirm("There's already data here. Do you want to replace it?".into()));
        }
        // On the range's sheet, which `paste` would leave to the active one. The selection
        // belongs to the active sheet: it follows the moved cells only when they are on it.
        let selection = s.doc()?.selection.clone();
        let pasted = paste_special(s, &json!({"what": "all", "at": to.a1(), "sheet": sheet}))?;
        if sheet != s.doc()?.wb.active_sheet() {
            s.doc_mut()?.selection = selection;
        }
        Ok(pasted)
    });
    if moved.is_err() {
        s.clipboard = kept;
    }
    moved
}

fn paste_text(s: &mut Session, p: &Json, text: &str) -> Result<Json> {
    let sheet = target_sheet(s, p)?;
    let at = cell_param_on(s, p, "at", sheet)?.unwrap_or(s.doc()?.selection.current().start);
    let rows: Vec<Vec<String>> = parse_tsv(text);
    let h = rows.len();
    let w = rows.iter().map(Vec::len).max().unwrap_or(0);
    // The HTML flavour, when the host passed it: the number behind each cell's shown text. Read
    // only as far as the text's own shape, so spans in the markup can't expand without bound.
    let html = str_param(p, "html").map(|html| crate::clip_html::table_cells(html, h, w)).unwrap_or_default();
    edit(s, |cx| {
        cx.entry = true;
        for (ri, row) in rows.iter().enumerate() {
            for (ci, v) in row.iter().enumerate() {
                let Some(c) = at.offset(ri as i64, ci as i64) else { continue };
                let cell = text_cell(v, sheet, c, &mut cx.wb, html.get(ri).and_then(|r| r.get(ci)));
                let sh = cx.sheet_mut(sheet)?;
                match cell {
                    Some(cell) => sh.set_cell(c, cell),
                    None => {
                        sh.remove_cell(c);
                    }
                }
                cx.touch(sheet, c);
            }
        }
        if h > 0 && w > 0 {
            let end = at.offset_clamped(h as i64 - 1, w as i64 - 1);
            *cx.sel = crate::Selection { active: at, anchor: at, ranges: vec![RangeRef::new(at, end)] };
        }
        Ok(())
    })?;
    Ok(json!({"rows": h, "cols": w}))
}

/// The most cells Paste Special enters from external text.
const PASTE_SPECIAL_TEXT_CELLS: usize = 4_000_000;

/// One tab-separated field entered at `c` as if typed there, with the number its HTML recorded.
fn text_cell(v: &str, sheet: usize, c: CellRef, wb: &mut gridcraft_model::Workbook, html: Option<&crate::clip_html::HtmlCell>) -> Option<Cell> {
    let mut cell = input_to_cell(v, sheet, c, wb).unwrap_or_else(|_| {
        let style = wb.sheet(sheet).map(|sh| sh.style_id(c)).unwrap_or_default();
        Some(Cell::styled(gridcraft_core::cap_value(Value::text(v)), style))
    });
    if let Some(cl) = cell.as_mut() {
        numeric_from_html(cl, v, html, sheet, c, wb);
    }
    cell
}

/// The clipboard Paste Special works from: text from the system clipboard (`text`, with its
/// `html` flavour) when the host passed text that isn't GridCraft's own copy, else GridCraft's.
///
/// External text is entered into a scratch workbook as if typed where each field will land, over
/// that cell's own format (so a Text-formatted cell keeps "007" as text, and pasting All keeps
/// the destination's formatting, as pasting text does). The block sits where it will be pasted,
/// so formulas in the text keep the references they were written with; when there are formulas,
/// the scratch workbook is a copy of the destination's, calculated, so pasting Values gives the
/// results they would have there.
pub(super) fn paste_source(s: &Session, p: &Json, transpose: bool) -> Result<Clipboard> {
    let empty = || EngineError::Other("Nothing to paste.".into());
    if p.get("text").is_none() && p.get("html").is_none() {
        return s.clipboard.clone().ok_or_else(empty);
    }
    let text = str_param(p, "text").filter(|t| !t.is_empty()).ok_or_else(empty)?;
    if let Some(clip) = &s.clipboard
        && same_clipboard_text(&clip.text, text)
    {
        return Ok(clip.clone());
    }
    let too_large = || EngineError::Other("The copied text is too large for Paste Special; use Paste instead.".into());
    let sheet = target_sheet(s, p)?;
    let d = s.doc()?;
    let at = cell_param_on(s, p, "at", sheet)?.unwrap_or(d.selection.current().start);
    let rows = parse_tsv_bounded(text, PASTE_SPECIAL_TEXT_CELLS).ok_or_else(too_large)?;
    let h = rows.len();
    let w = rows.iter().map(Vec::len).max().unwrap_or(0);
    if h == 0 || w == 0 {
        return Err(EngineError::Other("Nothing to paste.".into()));
    }
    // Every cell of the block is entered (ragged rows too), so its area is capped.
    if h.saturating_mul(w) > PASTE_SPECIAL_TEXT_CELLS {
        return Err(too_large());
    }
    let html = str_param(p, "html").map(|html| crate::clip_html::table_cells(html, h, w)).unwrap_or_default();
    let dest = d.wb.sheet(sheet).ok_or(EngineError::NoDocument)?;
    let (height, width) = if transpose { (w, h) } else { (h, w) };
    let end = at.offset(height as i64 - 1, width as i64 - 1).ok_or_else(|| EngineError::Other("The copied cells don't fit here.".into()))?;
    let fill = |wb: &mut gridcraft_model::Workbook| {
        let mut formulas = false;
        for (ri, row) in rows.iter().enumerate() {
            for ci in 0..w {
                // Parse and calculate in the final orientation, using the destination style.
                let (dr, dc) = if transpose { (ci, ri) } else { (ri, ci) };
                let c = at.offset_clamped(dr as i64, dc as i64);
                if let Some(sh) = wb.sheet_mut(sheet) {
                    sh.set_cell(c, Cell::styled(Value::Empty, dest.style_id(c)));
                }
                let v = row.get(ci).map(String::as_str).unwrap_or_default();
                let cell = text_cell(v, sheet, c, wb, html.get(ri).and_then(|r| r.get(ci)));
                formulas |= cell.as_ref().is_some_and(|c| c.formula.is_some());
                if let Some(sh) = wb.sheet_mut(sheet) {
                    match cell {
                        Some(cell) => sh.set_cell(c, cell),
                        None => {
                            sh.remove_cell(c);
                        }
                    }
                }
            }
        }
        formulas
    };
    // Without formulas, a workbook holding just the block (cheap); with them, the destination's.
    let mut wb = gridcraft_model::Workbook::new();
    wb.styles = d.wb.styles.clone();
    wb.date_system = d.wb.date_system;
    wb.region = d.wb.region;
    wb.canonical_input = d.wb.canonical_input;
    while wb.sheets.len() <= sheet {
        wb.sheets.push(std::sync::Arc::new(gridcraft_model::Sheet::new(format!("Sheet{}", wb.sheets.len() + 1))));
    }
    if fill(&mut wb) {
        wb = (*d.wb).clone();
        fill(&mut wb);
        gridcraft_calc::Calc::new().recalc_all(&mut wb);
        // Text carries only cell contents: the destination's own notes, links, rules, merges,
        // pictures and widths are not part of what's pasted.
        if let Some(sh) = wb.sheet_mut(sheet) {
            sh.comments.clear();
            sh.hyperlinks.clear();
            sh.validations.clear();
            sh.merges.clear();
            sh.cell_pictures.clear();
            sh.cols.clear();
        }
    }
    let range = RangeRef::new(at, end);
    // Uid 0 is never a document's, so styles are re-interned and nothing is moved as a cut.
    Ok(Clipboard {
        wb: std::sync::Arc::new(wb),
        sheet,
        range,
        selected: range,
        cut: false,
        doc_uid: 0,
        text: String::new(),
        areas: Vec::new(),
        trust: d.trust,
    })
}

/// Recover a source number when local input parsing left text or misread foreign separators.
/// Matching the tab-separated field prevents a stale or misaligned HTML table from changing it.
fn numeric_from_html(
    cell: &mut Cell,
    field: &str,
    html: Option<&crate::clip_html::HtmlCell>,
    sheet: usize,
    at: CellRef,
    wb: &mut gridcraft_model::Workbook,
) {
    let Some(hc) = html else { return };
    let Some(n) = hc.num else { return };
    let text = matches!(cell.value, Value::Text(_));
    if cell.formula.is_some() || !(text || matches!(cell.value, Value::Number(parsed) if parsed != n)) {
        return;
    }
    // Inspect the destination before automatic grouping or date formats from input_to_cell.
    let Some(sh) = wb.sheet(sheet) else { return };
    let style = wb.styles.get(sh.style_id(at));
    let format = style.num_fmt.as_str();
    if format == "@" || crate::clip_html::normalized(&hc.text) != crate::clip_html::normalized(field) {
        return;
    }
    // Only foreign notation can override a parsed number. Local input keeps the destination's
    // conversion, such as entering 3 into a percentage cell as 3%.
    let code = crate::clip_html::source_format(field, n, wb.input_region(), text);
    if code.is_none() {
        // Unrecognised labels can still carry a number. Repeated grouping separators in a
        // numeric field, however, must reproduce the source before we trust its number.
        let amount = field.trim_matches(|c: char| c.is_whitespace() || matches!(c, '+' | '-' | '%' | '(' | ')'));
        let numeric = |s: &str| s.trim().trim_start_matches(['+', '-']).bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b','));
        let grouped = amount.matches(',').nth(1).is_some()
            && (numeric(amount)
                || gridcraft_core::region::all()
                    .iter()
                    .any(|r| amount.strip_prefix(r.currency).or_else(|| amount.strip_suffix(r.currency)).is_some_and(numeric)));
        if !text || grouped {
            return;
        }
    }
    cell.value = Value::number(n);
    if format == "General"
        && let Some(code) = code
    {
        cell.style = wb.styles.derive(cell.style, |s| s.num_fmt = gridcraft_model::NumFmt::new(&code));
    }
}

/// Tab-separated text with Excel-style quoting.
pub(crate) fn parse_tsv(text: &str) -> Vec<Vec<String>> {
    parse_tsv_bounded(text, usize::MAX).unwrap_or_default()
}

/// [`parse_tsv`] that gives up (`None`) once the text holds more than `max_fields` fields, before
/// building the rest.
pub(super) fn parse_tsv_bounded(text: &str, max_fields: usize) -> Option<Vec<Vec<String>>> {
    let mut fields = 0usize;
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    // Text read again as unquoted, ahead of the rest of the input: a field that opened with a
    // quote but turned out not to be quoted.
    let mut replay: std::collections::VecDeque<char> = std::collections::VecDeque::new();
    // Text is replayed at most as much as the input is long; past that, quotes are text, so
    // hostile input full of fields that only look quoted reads in linear time.
    let mut replay_budget = text.len();
    let mut quoted = false;
    let mut at_start = true;
    // A quoted field's text as it stands in the input, for a field that turns out not to be one.
    let mut raw = String::new();
    loop {
        let c = match replay.pop_front().or_else(|| chars.next()) {
            Some(c) => c,
            // A quote that never closes: the field is its text as written.
            None if quoted => {
                quoted = false;
                field.clear();
                field.push('"');
                replay_budget = replay_budget.saturating_sub(raw.len());
                replay.extend(raw.chars().skip(1));
                raw.clear();
                continue;
            }
            None => break,
        };
        if quoted {
            raw.push(c);
            if c == '"' {
                let next = replay.front().copied().or_else(|| chars.peek().copied());
                if next == Some('"') {
                    field.push('"');
                    raw.push('"');
                    if replay.pop_front().is_none() {
                        chars.next();
                    }
                } else {
                    quoted = false;
                    // A field is quoted only when its closing quote ends it, as Excel reads it:
                    // `"hi" there` is that text, quotes included, and a tab or line break inside
                    // it still ends the cell, as if the leading quote weren't there.
                    if !matches!(next, None | Some('\t' | '\n' | '\r')) {
                        field.clear();
                        field.push('"');
                        replay_budget = replay_budget.saturating_sub(raw.len());
                        let rest: Vec<char> = std::mem::take(&mut raw).chars().skip(1).collect();
                        for ch in rest.into_iter().rev() {
                            replay.push_front(ch);
                        }
                    }
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if at_start && replay_budget > 0 => {
                quoted = true;
                at_start = false;
                raw = String::from('"');
            }
            '\t' => {
                fields = fields.saturating_add(1);
                if fields > max_fields {
                    return None;
                }
                row.push(std::mem::take(&mut field));
                at_start = true;
            }
            '\r' => {}
            '\n' => {
                fields = fields.saturating_add(1);
                if fields > max_fields {
                    return None;
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                at_start = true;
            }
            _ => {
                field.push(c);
                at_start = false;
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        if fields >= max_fields {
            return None;
        }
        row.push(field);
        rows.push(row);
    }
    Some(rows)
}
