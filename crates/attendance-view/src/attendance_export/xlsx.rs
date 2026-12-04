use chrono::Datelike;
use rust_xlsxwriter::{Color, Format, FormatPattern, Workbook};

use super::{IdentityMode, MonthlyExport, ReportHeader, ReportStyle, activity_days, activity_mark};

/// Excel stores times as fractions of a day, so a duration in seconds
/// becomes `seconds / 86400` in the Times style.
fn seconds_to_day_fraction(seconds: i64) -> f64 {
    seconds.max(0) as f64 / 86_400.0
}

pub fn to_xlsx(
    export: &MonthlyExport,
    identity_mode: IdentityMode,
    header: &ReportHeader,
    style: ReportStyle,
) -> anyhow::Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let header_format = Format::new()
        .set_bold()
        .set_pattern(FormatPattern::Solid)
        .set_foreground_color(Color::RGB(0xD9E1F2))
        .set_background_color(Color::RGB(0xD9E1F2));

    let sheet_name = format!("{}-{:02}", export.year_month.year, export.year_month.month);
    let worksheet = workbook.add_worksheet();
    worksheet.set_name(sheet_name)?;

    // Header block in the A1 area: title, project, reporter and TA lines,
    // then a blank row before the table header.
    let title_format = Format::new().set_bold().set_font_size(14);
    worksheet.write_string_with_format(0, 0, header.title(export.year_month), &title_format)?;
    worksheet.write_string(1, 0, header.project_line())?;
    worksheet.write_string(2, 0, header.reporter_line())?;
    worksheet.write_string(3, 0, header.ta_line())?;
    const TABLE_HEADER_ROW: u32 = 5;

    // The report form shows school year, department/course and real name
    // only; generation, role and Discord names stay in the CSV data export.
    let identity_columns: u16 = 3;
    let total_column = identity_columns + export.dates.len() as u16;

    let mut headers: Vec<String> = vec!["学年".into(), "学科・コース".into(), "氏名".into()];
    for date in &export.dates {
        headers.push(format!("{}/{}", date.month(), date.day()));
    }
    headers.push("合計".into());
    for (index, header) in headers.iter().enumerate() {
        worksheet.write_string_with_format(
            TABLE_HEADER_ROW,
            index as u16,
            header,
            &header_format,
        )?;
    }

    // The school year stays a number so it can still be sorted and
    // filtered numerically; the number format renders it as 「2年」 like
    // the PDF form, instead of a bare "2" (#41).
    let school_year_format = Format::new().set_num_format("0\"年\"");
    for (row_index, row) in export.rows.iter().enumerate() {
        let sheet_row = TABLE_HEADER_ROW + 1 + row_index as u32;
        if let Some(school_year) = row.school_year {
            worksheet.write_number_with_format(
                sheet_row,
                0,
                school_year as f64,
                &school_year_format,
            )?;
        }
        worksheet.write_string(
            sheet_row,
            1,
            row.department_course.as_deref().unwrap_or_default(),
        )?;
        // Strings are stored as string cells, never formulas, so values
        // starting with `=` stay literal without CSV-style sanitizing.
        worksheet.write_string(sheet_row, 2, identity_mode.name(row))?;
        let mut column = identity_columns;
        match style {
            ReportStyle::Marks => {
                for seconds in &row.daily_seconds {
                    let mark = activity_mark(*seconds);
                    if !mark.is_empty() {
                        worksheet.write_string(sheet_row, column, mark)?;
                    }
                    column += 1;
                }
                worksheet.write_number(sheet_row, total_column, activity_days(row) as f64)?;
            }
            ReportStyle::Times => {
                let time_format = Format::new().set_num_format("[h]:mm");
                for seconds in &row.daily_seconds {
                    worksheet.write_number_with_format(
                        sheet_row,
                        column,
                        seconds_to_day_fraction(*seconds),
                        &time_format,
                    )?;
                    column += 1;
                }
                worksheet.write_number_with_format(
                    sheet_row,
                    total_column,
                    seconds_to_day_fraction(row.total_seconds),
                    &time_format,
                )?;
            }
        }
    }

    worksheet.set_column_width(0, 6)?;
    worksheet.set_column_width(1, 24)?;
    worksheet.set_column_width(2, 20)?;
    let day_width = match style {
        ReportStyle::Marks => 4,
        ReportStyle::Times => 7,
    };
    let mut column = identity_columns;
    for _ in &export.dates {
        worksheet.set_column_width(column, day_width)?;
        column += 1;
    }
    worksheet.set_column_width(total_column, 8)?;
    worksheet.set_freeze_panes(TABLE_HEADER_ROW + 1, identity_columns)?;

    // Print setup: A4 landscape, the whole month fits on one page width,
    // with the header block and table header repeated on every page.
    worksheet.set_paper_size(9); // A4
    worksheet.set_landscape();
    worksheet.set_print_fit_to_pages(1, 0);
    worksheet.set_margins(0.25, 0.25, 0.4, 0.4, 0.2, 0.2);
    worksheet.set_repeat_rows(0, TABLE_HEADER_ROW)?;

    if !export.notices.is_empty() {
        let notices = workbook.add_worksheet();
        notices.set_name("注記")?;
        notices.set_column_width(0, 100)?;
        for (index, notice) in export.notices.iter().enumerate() {
            notices.write_string(index as u32, 0, notice)?;
        }
    }

    Ok(workbook.save_to_buffer()?)
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::attendance::YearMonth;
    use crate::attendance_export::ExportRow;

    fn sample_export(notices: Vec<String>) -> MonthlyExport {
        MonthlyExport {
            year_month: YearMonth {
                year: 2026,
                month: 8,
            },
            dates: vec![NaiveDate::from_ymd_opt(2026, 8, 1).unwrap()],
            rows: vec![ExportRow {
                user_id: 1,
                display_name: "山田".into(),
                generation: Some(5),
                school_year: Some(2),
                department_course: Some("理工学部 機械科学コース".into()),
                real_name: Some("山田太郎".into()),
                role: Some("代表".into()),
                name_reading: Some("やまだたろう".into()),
                daily_seconds: vec![3600],
                total_seconds: 3600,
            }],
            notices,
        }
    }

    #[test]
    fn seconds_convert_to_day_fractions() {
        assert_eq!(seconds_to_day_fraction(0), 0.0);
        assert_eq!(seconds_to_day_fraction(3600), 1.0 / 24.0);
        assert_eq!(seconds_to_day_fraction(-1), 0.0);
    }

    #[test]
    fn generates_a_zip_based_workbook_for_both_identity_modes() {
        for identity_mode in [IdentityMode::WithDiscordName, IdentityMode::RealNameOnly] {
            let xlsx = to_xlsx(
                &sample_export(Vec::new()),
                identity_mode,
                &ReportHeader::default(),
                ReportStyle::Marks,
            )
            .unwrap();
            // xlsx is a zip archive; a workbook with styles and a sheet is
            // several kilobytes, never a trivial stub.
            assert!(xlsx.starts_with(b"PK"));
            assert!(xlsx.len() > 1_000);
        }
    }

    fn zip_entry(xlsx: &[u8], name: &str) -> String {
        use std::io::Read;
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(xlsx)).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut text = String::new();
        entry.read_to_string(&mut text).unwrap();
        text
    }

    /// Extracts the `<c ...>...</c>` element for a cell reference from sheet XML.
    fn cell_element(sheet_xml: &str, reference: &str) -> Option<String> {
        let marker = format!("r=\"{reference}\"");
        let start = sheet_xml.find(&marker)?;
        let open_start = sheet_xml[..start].rfind("<c ")?;
        let end = sheet_xml[start..].find("</c>")? + start + "</c>".len();
        Some(sheet_xml[open_start..end].to_owned())
    }

    fn attribute(element: &str, name: &str) -> Option<String> {
        let marker = format!(" {name}=\"");
        let start = element.find(&marker)? + marker.len();
        let end = element[start..].find('"')? + start;
        Some(element[start..end].to_owned())
    }

    /// Resolves a cell style index (`s` attribute) to its number format
    /// code through styles.xml.
    fn number_format_code(styles_xml: &str, style_index: &str) -> Option<String> {
        let index: usize = style_index.parse().ok()?;
        let xfs_start = styles_xml.find("<cellXfs")?;
        let xfs_end = styles_xml[xfs_start..].find("</cellXfs>")? + xfs_start;
        let xf = styles_xml[xfs_start..xfs_end]
            .split("<xf ")
            .nth(index + 1)?;
        let format_id = attribute(&format!("<xf {xf}"), "numFmtId")?;
        if let Ok(id) = format_id.parse::<u32>() {
            // Built-in formats below 164 have no custom formatCode entry;
            // only the custom 「年」 format is relevant here.
            if id < 164 {
                return None;
            }
        }
        let numfmts_start = styles_xml.find("<numFmts")?;
        let numfmts_end = styles_xml[numfmts_start..].find("</numFmts>")? + numfmts_start;
        for entry in styles_xml[numfmts_start..numfmts_end].split("<numFmt ") {
            let entry = format!("<numFmt {entry}");
            if attribute(&entry, "numFmtId").as_deref() == Some(format_id.as_str()) {
                return attribute(&entry, "formatCode");
            }
        }
        None
    }

    #[test]
    fn school_year_cell_is_numeric_with_a_year_number_format() {
        let xlsx = to_xlsx(
            &sample_export(Vec::new()),
            IdentityMode::WithDiscordName,
            &ReportHeader::default(),
            ReportStyle::Marks,
        )
        .unwrap();
        let sheet = zip_entry(&xlsx, "xl/worksheets/sheet1.xml");
        let styles = zip_entry(&xlsx, "xl/styles.xml");
        // The first data row is Excel row 7 (header block + table header).
        let cell = cell_element(&sheet, "A7").expect("school year cell exists");
        // The stored value is the number 2, not the string "2年".
        assert!(cell.contains("<v>2</v>"), "cell: {cell}");
        assert!(!cell.contains("t=\"s\""), "cell: {cell}");
        // Its style resolves to the custom numeric format 0"年".
        let style = attribute(&cell, "s").expect("school year cell has a style");
        let code = number_format_code(&styles, &style).expect("custom number format");
        assert!(code.contains('年'), "format code: {code}");
        assert!(code.starts_with('0'), "format code: {code}");
    }

    #[test]
    fn unregistered_school_year_writes_no_year_cell() {
        let mut export = sample_export(Vec::new());
        export.rows[0].school_year = None;
        let xlsx = to_xlsx(
            &export,
            IdentityMode::WithDiscordName,
            &ReportHeader::default(),
            ReportStyle::Marks,
        )
        .unwrap();
        let sheet = zip_entry(&xlsx, "xl/worksheets/sheet1.xml");
        assert!(cell_element(&sheet, "A7").is_none());
    }

    #[test]
    fn generates_a_workbook_with_a_notices_sheet() {
        let xlsx = to_xlsx(
            &sample_export(vec!["暫定集計".into()]),
            IdentityMode::WithDiscordName,
            &ReportHeader::default(),
            ReportStyle::Times,
        )
        .unwrap();
        assert!(xlsx.starts_with(b"PK"));
        assert!(xlsx.len() > 1_000);
    }
}
