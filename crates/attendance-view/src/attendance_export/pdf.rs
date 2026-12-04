use std::{env, path::PathBuf};

use chrono::Datelike;
use printpdf::{
    Color, Line, LinePoint, Mm, Op, PaintMode, ParsedFont, PdfDocument, PdfFontHandle, PdfPage,
    PdfSaveOptions, Point, Pt, Rect, Rgb, TextItem,
};

use super::{
    ExportRow, IdentityMode, MonthlyExport, ReportHeader, ReportStyle, activity_days,
    activity_mark, format_cell_duration,
};

pub(super) fn pdf_font_path() -> anyhow::Result<PathBuf> {
    if let Ok(path) = env::var("ATTENDANCE_PDF_FONT_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        anyhow::bail!(
            "ATTENDANCE_PDF_FONT_PATH に指定したフォントが存在しない: {}",
            path.display()
        );
    }
    let candidates = [
        PathBuf::from(r"C:\Windows\Fonts\NotoSansJP-VF.ttf"),
        PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansJP-Regular.ttf"),
        PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
        PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJKjp-Regular.otf"),
    ];
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "日本語PDF用フォントが見つからない。ATTENDANCE_PDF_FONT_PATH に TTF・OTF・TTC フォントを指定してほしい"
            )
        })
}

fn add_pdf_text(
    ops: &mut Vec<Op>,
    font: &PdfFontHandle,
    text: impl Into<String>,
    x: f32,
    y: f32,
    size: f32,
) {
    ops.push(Op::SetFont {
        font: font.clone(),
        size: Pt(size),
    });
    ops.push(Op::StartTextSection);
    ops.push(Op::SetTextCursor {
        pos: Point {
            x: Mm(x).into(),
            y: Mm(y).into(),
        },
    });
    ops.push(Op::ShowText {
        items: vec![TextItem::Text(text.into())],
    });
    ops.push(Op::EndTextSection);
}

#[derive(Debug, PartialEq)]
struct UserInfoLayout {
    lines: Vec<String>,
    font_size: f32,
    line_height: f32,
}

fn pdf_character_width_em(character: char) -> f32 {
    if character.is_ascii() || ('\u{ff61}'..='\u{ff9f}').contains(&character) {
        0.55
    } else {
        1.0
    }
}

fn wrap_pdf_text(value: &str, max_width_pt: f32, font_size: f32) -> Vec<String> {
    if value.is_empty() {
        return vec![String::new()];
    }

    let mut lines = Vec::new();
    let mut line = String::new();
    let mut line_width_pt = 0.0_f32;
    let mut previous_was_carriage_return = false;
    for character in value.chars() {
        if character == '\r' || character == '\n' {
            if character == '\n' && previous_was_carriage_return {
                previous_was_carriage_return = false;
                continue;
            }
            lines.push(std::mem::take(&mut line));
            line_width_pt = 0.0;
            previous_was_carriage_return = character == '\r';
            continue;
        }
        previous_was_carriage_return = false;
        let character_width_pt = pdf_character_width_em(character) * font_size;
        if !line.is_empty() && line_width_pt + character_width_pt > max_width_pt {
            lines.push(std::mem::take(&mut line));
            line_width_pt = 0.0;
        }
        line.push(character);
        line_width_pt += character_width_pt;
    }
    lines.push(line);
    lines
}

/// Wrap one cell's text into the cell, shrinking the font until it fits
/// the row height. Used for the department/course and name columns, whose
/// layout mirrors the Excel sheet's separate columns.
fn layout_cell_text(text: &str, cell_width: f32, row_height: f32) -> UserInfoLayout {
    const MM_TO_PT: f32 = 72.0 / 25.4;
    const MAX_FONT_SIZE: f32 = 7.0;
    const MIN_HORIZONTAL_PADDING: f32 = 1.0;
    const VERTICAL_PADDING: f32 = 0.6;

    let max_width_pt = (cell_width - MIN_HORIZONTAL_PADDING * 2.0) * MM_TO_PT;
    let available_height = row_height - VERTICAL_PADDING * 2.0;
    let mut font_size = MAX_FONT_SIZE;

    loop {
        let lines = wrap_pdf_text(text, max_width_pt, font_size);
        let line_height = font_size * 0.3528 * 1.12;
        if line_height * lines.len() as f32 <= available_height {
            return UserInfoLayout {
                lines,
                font_size,
                line_height,
            };
        }
        font_size *= 0.9;
    }
}

fn fill_rect_mm(ops: &mut Vec<Op>, x: f32, top: f32, width: f32, height: f32) {
    const MM_TO_PT: f32 = 72.0 / 25.4;
    ops.push(Op::SetFillColor {
        col: Color::Rgb(Rgb {
            r: 0xD9 as f32 / 255.0,
            g: 0xE1 as f32 / 255.0,
            b: 0xF2 as f32 / 255.0,
            icc_profile: None,
        }),
    });
    ops.push(Op::DrawRectangle {
        rectangle: Rect {
            x: Pt(x * MM_TO_PT),
            y: Pt((top - height) * MM_TO_PT),
            width: Pt(width * MM_TO_PT),
            height: Pt(height * MM_TO_PT),
            mode: Some(PaintMode::Fill),
            winding_order: None,
        },
    });
    // Text is filled with the current fill color; restore black.
    ops.push(Op::SetFillColor {
        col: Color::Rgb(Rgb {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            icc_profile: None,
        }),
    });
}

fn centered_text_y(top: f32, row_height: f32, font_size: f32) -> f32 {
    let font_height_mm = font_size * 0.3528;
    top - row_height / 2.0 - font_height_mm * 0.3
}

fn add_pdf_grid(
    ops: &mut Vec<Op>,
    x_positions: &[f32],
    top: f32,
    row_height: f32,
    row_count: usize,
) {
    let Some((&first_x, &last_x)) = x_positions.first().zip(x_positions.last()) else {
        return;
    };
    let bottom = top - row_height * row_count as f32;
    ops.push(Op::SetOutlineThickness { pt: Pt(0.2) });
    for &x in x_positions {
        ops.push(Op::DrawLine {
            line: Line {
                points: vec![
                    LinePoint {
                        p: Point {
                            x: Mm(x).into(),
                            y: Mm(top).into(),
                        },
                        bezier: false,
                    },
                    LinePoint {
                        p: Point {
                            x: Mm(x).into(),
                            y: Mm(bottom).into(),
                        },
                        bezier: false,
                    },
                ],
                is_closed: false,
            },
        });
    }
    for row_index in 0..=row_count {
        let y = top - row_height * row_index as f32;
        ops.push(Op::DrawLine {
            line: Line {
                points: vec![
                    LinePoint {
                        p: Point {
                            x: Mm(first_x).into(),
                            y: Mm(y).into(),
                        },
                        bezier: false,
                    },
                    LinePoint {
                        p: Point {
                            x: Mm(last_x).into(),
                            y: Mm(y).into(),
                        },
                        bezier: false,
                    },
                ],
                is_closed: false,
            },
        });
    }
}

fn add_pdf_table(
    ops: &mut Vec<Op>,
    export: &MonthlyExport,
    rows: &[ExportRow],
    font: &PdfFontHandle,
    top: f32,
    identity_mode: IdentityMode,
    style: ReportStyle,
) {
    // Column layout mirrors the Excel sheet: school year, department/course
    // and name in separate columns, then one column per day and the total.
    let page_width = 297.0_f32;
    let margin = 8.0_f32;
    let year_width = 10.0_f32;
    let department_width = 44.0_f32;
    let name_width = 34.0_f32;
    let total_width = 14.0_f32;
    let day_width =
        (page_width - margin * 2.0 - year_width - department_width - name_width - total_width)
            / export.dates.len().max(1) as f32;
    let mut x_positions = vec![
        margin,
        margin + year_width,
        margin + year_width + department_width,
        margin + year_width + department_width + name_width,
    ];
    let days_start = margin + year_width + department_width + name_width;
    x_positions.extend((1..=export.dates.len()).map(|index| days_start + day_width * index as f32));
    x_positions.push(page_width - margin);

    let row_height = 8.0_f32;
    // Header row shading matches the Excel sheet's fill.
    fill_rect_mm(ops, margin, top, page_width - margin * 2.0, row_height);
    add_pdf_grid(ops, &x_positions, top, row_height, rows.len() + 1);

    let header_labels = ["学年", "学科・コース", "氏名"];
    for (index, label) in header_labels.iter().enumerate() {
        add_pdf_text(
            ops,
            font,
            *label,
            x_positions[index] + 1.0,
            centered_text_y(top, row_height, 7.0),
            7.0,
        );
    }
    for (index, date) in export.dates.iter().enumerate() {
        add_pdf_text(
            ops,
            font,
            format!("{}/{}", date.month(), date.day()),
            x_positions[index + 3] + 0.3,
            centered_text_y(top, row_height, 6.0),
            6.0,
        );
    }
    add_pdf_text(
        ops,
        font,
        "合計",
        x_positions[x_positions.len() - 2] + 1.0,
        centered_text_y(top, row_height, 7.0),
        7.0,
    );

    for (row_index, row) in rows.iter().enumerate() {
        let row_top = top - row_height * (row_index + 1) as f32;
        if let Some(school_year) = row.school_year {
            add_pdf_text(
                ops,
                font,
                format!("{school_year}年"),
                x_positions[0] + 1.0,
                centered_text_y(row_top, row_height, 7.0),
                7.0,
            );
        }
        for (column, (text, width)) in [
            (
                row.department_course.as_deref().unwrap_or_default(),
                department_width,
            ),
            (identity_mode.name(row), name_width),
        ]
        .iter()
        .enumerate()
        {
            let layout = layout_cell_text(text, *width, row_height);
            let text_height = layout.line_height * layout.lines.len() as f32;
            let font_height = layout.font_size * 0.3528;
            let first_baseline = row_top - (row_height - text_height) / 2.0 - font_height * 0.8;
            for (line_index, line) in layout.lines.into_iter().enumerate() {
                add_pdf_text(
                    ops,
                    font,
                    line,
                    x_positions[column + 1] + 1.0,
                    first_baseline - layout.line_height * line_index as f32,
                    layout.font_size,
                );
            }
        }
        for (day_index, seconds) in row.daily_seconds.iter().enumerate() {
            let text = match style {
                ReportStyle::Marks => activity_mark(*seconds).to_owned(),
                ReportStyle::Times => format_cell_duration(*seconds),
            };
            if !text.is_empty() {
                add_pdf_text(
                    ops,
                    font,
                    text,
                    x_positions[day_index + 3] + 0.3,
                    centered_text_y(row_top, row_height, 5.8),
                    5.8,
                );
            }
        }
        let total_text = match style {
            ReportStyle::Marks => activity_days(row).to_string(),
            ReportStyle::Times => format_cell_duration(row.total_seconds),
        };
        add_pdf_text(
            ops,
            font,
            total_text,
            x_positions[x_positions.len() - 2] + 1.0,
            centered_text_y(row_top, row_height, 6.3),
            6.3,
        );
    }
}

pub fn to_pdf(
    export: &MonthlyExport,
    identity_mode: IdentityMode,
    header: &ReportHeader,
    style: ReportStyle,
) -> anyhow::Result<Vec<u8>> {
    let font_path = pdf_font_path()?;
    let font_bytes = std::fs::read(&font_path)
        .map_err(|error| anyhow::anyhow!("PDFフォントを読み込めない: {error}"))?;
    let parsed_font = ParsedFont::from_bytes(&font_bytes, 0, &mut Vec::new())
        .ok_or_else(|| anyhow::anyhow!("PDFフォントを解析できない"))?;
    render_pdf(export, identity_mode, header, style, parsed_font)
}

fn validate_text_glyphs(font: &ParsedFont, ops: &[Op]) -> anyhow::Result<()> {
    for op in ops {
        if let Op::ShowText { items } = op {
            for item in items {
                if let TextItem::Text(text) = item {
                    for character in text.chars().filter(|c| !c.is_whitespace()) {
                        anyhow::ensure!(
                            font.lookup_glyph_index(character as u32)
                                .is_some_and(|id| id != 0),
                            "PDFフォントに必要な字形がない (U+{:04X})。対応する日本語フォントを指定してほしい。",
                            character as u32
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn render_pdf(
    export: &MonthlyExport,
    identity_mode: IdentityMode,
    header: &ReportHeader,
    style: ReportStyle,
    parsed_font: ParsedFont,
) -> anyhow::Result<Vec<u8>> {
    let title = format!(
        "活動時間集計 {}-{:02}",
        export.year_month.year, export.year_month.month
    );
    let mut document = PdfDocument::new(&title);
    let font_id = document.add_font(&parsed_font);
    let font = PdfFontHandle::External(font_id);

    let rows_per_page = 19;
    let row_chunks = if export.rows.is_empty() {
        vec![&[][..]]
    } else {
        export.rows.chunks(rows_per_page).collect::<Vec<_>>()
    };
    let mut pages = Vec::with_capacity(row_chunks.len());
    for (page_index, rows) in row_chunks.into_iter().enumerate() {
        let mut ops = Vec::new();
        let first_page = page_index == 0;
        if first_page {
            // Report header block: academic-year title, then project,
            // reporter and TA confirmation lines.
            add_pdf_text(
                &mut ops,
                &font,
                header.title(export.year_month),
                8.0,
                201.0,
                13.0,
            );
            add_pdf_text(&mut ops, &font, header.project_line(), 8.0, 194.5, 9.0);
            add_pdf_text(&mut ops, &font, header.reporter_line(), 8.0, 188.5, 9.0);
            add_pdf_text(&mut ops, &font, header.ta_line(), 8.0, 182.5, 9.0);
        } else {
            add_pdf_text(
                &mut ops,
                &font,
                format!(
                    "活動時間集計 {}-{:02}",
                    export.year_month.year, export.year_month.month
                ),
                8.0,
                201.0,
                10.0,
            );
            add_pdf_text(
                &mut ops,
                &font,
                format!("続き ({})", page_index + 1),
                260.0,
                201.0,
                5.0,
            );
        }
        let mut notice_y = if first_page { 176.0 } else { 195.0 };
        for notice in &export.notices {
            add_pdf_text(
                &mut ops,
                &font,
                format!("注記: {notice}"),
                8.0,
                notice_y,
                5.0,
            );
            notice_y -= 5.0;
        }
        let table_top = if first_page { 168.0 } else { 185.0 };
        add_pdf_table(
            &mut ops,
            export,
            rows,
            &font,
            table_top,
            identity_mode,
            style,
        );
        // Check the actual rendered text, including headings, names and notes.
        // Never report a successful attachment whose text becomes .notdef boxes.
        validate_text_glyphs(&parsed_font, &ops)?;
        pages.push(PdfPage::new(Mm(297.0), Mm(210.0), ops));
    }

    let mut warnings = Vec::new();
    let options = PdfSaveOptions {
        subset_fonts: true,
        ..PdfSaveOptions::default()
    };
    let bytes = document.with_pages(pages).save(&options, &mut warnings);
    for warning in warnings {
        tracing::warn!(?warning, "PDF generation warning");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_font(text: &str) -> ParsedFont {
        ParsedFont::with_glyph_data(
            Vec::new(),
            0,
            None,
            text.chars().map(|c| (c as u32, 1)).collect(),
            Default::default(),
            1000,
            printpdf::FontMetrics {
                ascent: 800,
                descent: -200,
            },
        )
    }

    #[test]
    fn checks_japanese_latin_and_notdef_glyphs() {
        let text = "活動時間集計ユーザー情報山田太郎あいうえお 0123";
        let ops = vec![Op::ShowText {
            items: vec![TextItem::Text(text.into())],
        }];
        let mut font = test_font(text);
        assert!(validate_text_glyphs(&font, &ops).is_ok());
        font.set_codepoint_mapping('山' as u32, 0);
        assert!(validate_text_glyphs(&font, &ops).is_err());
        assert!(validate_text_glyphs(&test_font("0123"), &ops).is_err());
    }

    #[test]
    fn production_render_rejects_unsupported_japanese_before_saving() {
        let export = MonthlyExport {
            year_month: crate::attendance::YearMonth {
                year: 2026,
                month: 8,
            },
            dates: vec![],
            rows: vec![],
            notices: vec![],
        };
        let error = render_pdf(
            &export,
            IdentityMode::WithDiscordName,
            &ReportHeader::default(),
            ReportStyle::Marks,
            test_font("0123456789-"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("PDFフォントに必要な字形がない"));
    }

    #[test]
    fn wraps_long_department_text_without_losing_characters() {
        let department = "非常に長い学科コース名を持つ帳票確認用理工学部機械科学コース第二文字列";
        let layout = layout_cell_text(department, 44.0, 8.0);
        assert!(layout.lines.len() > 1);
        assert!(layout.font_size >= 3.0);
        assert!(layout.line_height * layout.lines.len() as f32 <= 8.0 - 1.2);
        assert_eq!(layout.lines.concat(), department);
        assert!(!layout.lines.iter().any(|line| line.contains('…')));

        let max_width_pt = (44.0 - 2.0) * (72.0 / 25.4);
        for line in layout.lines {
            let width_pt = line.chars().map(pdf_character_width_em).sum::<f32>() * layout.font_size;
            assert!(width_pt <= max_width_pt + f32::EPSILON);
        }
    }

    #[test]
    fn real_name_only_pdf_identity_excludes_discord_name() {
        let row = ExportRow {
            user_id: 1,
            display_name: "Discord表示名".into(),
            generation: None,
            school_year: None,
            department_course: None,
            real_name: None,
            role: None,
            name_reading: None,
            daily_seconds: Vec::new(),
            total_seconds: 0,
        };

        assert_eq!(IdentityMode::RealNameOnly.name(&row), "未設定");
    }
}
