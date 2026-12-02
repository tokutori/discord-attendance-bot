use chrono::Datelike;
use rust_xlsxwriter::{Color, Format, FormatPattern, Workbook};

use super::{IdentityMode, MonthlyExport, ReportHeader};

/// Excel stores times as fractions of a day, so a duration in seconds becomes
/// `seconds / 86400`. Negative values cannot be displayed as times and are
/// clamped to zero, matching the CSV/PDF duration formatting.
fn seconds_to_day_fraction(seconds: i64) -> f64 {
    seconds.max(0) as f64 / 86_400.0
}

pub fn to_xlsx(
    export: &MonthlyExport,
    identity_mode: IdentityMode,
    header: &ReportHeader,
) -> anyhow::Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let header_format = Format::new()
        .set_bold()
        .set_pattern(FormatPattern::Solid)
        .set_foreground_color(Color::RGB(0xD9E1F2))
        .set_background_color(Color::RGB(0xD9E1F2));
    let time_format = Format::new().set_num_format("[h]:mm");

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

    let identity_columns: u16 = match identity_mode {
        IdentityMode::WithDiscordName => 6,
        IdentityMode::RealNameOnly => 5,
    };
    let total_column = identity_columns + export.dates.len() as u16;

    let mut headers: Vec<String> = vec![
        "代".into(),
        "学年".into(),
        "学科・コース".into(),
        "本名".into(),
        "役割".into(),
    ];
    if identity_mode == IdentityMode::WithDiscordName {
        headers.push("Discord表示名".into());
    }
    for date in &export.dates {
        headers.push(format!("{}日", date.day()));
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

    for (row_index, row) in export.rows.iter().enumerate() {
        let sheet_row = TABLE_HEADER_ROW + 1 + row_index as u32;
        if let Some(generation) = row.generation {
            worksheet.write_number(sheet_row, 0, generation as f64)?;
        }
        if let Some(school_year) = row.school_year {
            worksheet.write_number(sheet_row, 1, school_year as f64)?;
        }
        worksheet.write_string(
            sheet_row,
            2,
            row.department_course.as_deref().unwrap_or_default(),
        )?;
        // Strings are stored as string cells, never formulas, so values
        // starting with `=` stay literal without CSV-style sanitizing.
        worksheet.write_string(sheet_row, 3, identity_mode.name(row))?;
        worksheet.write_string(sheet_row, 4, row.role.as_deref().unwrap_or_default())?;
        let mut column = 5_u16;
        if identity_mode == IdentityMode::WithDiscordName {
            worksheet.write_string(sheet_row, column, &row.display_name)?;
            column += 1;
        }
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

    worksheet.set_column_width(0, 6)?;
    worksheet.set_column_width(1, 6)?;
    worksheet.set_column_width(2, 24)?;
    worksheet.set_column_width(3, 20)?;
    worksheet.set_column_width(4, 16)?;
    let mut column = 5_u16;
    if identity_mode == IdentityMode::WithDiscordName {
        worksheet.set_column_width(column, 20)?;
        column += 1;
    }
    for _ in &export.dates {
        worksheet.set_column_width(column, 6)?;
        column += 1;
    }
    worksheet.set_column_width(total_column, 8)?;
    worksheet.set_freeze_panes(TABLE_HEADER_ROW + 1, identity_columns)?;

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
        assert_eq!(seconds_to_day_fraction(86_400), 1.0);
        assert_eq!(seconds_to_day_fraction(-1), 0.0);
    }

    #[test]
    fn generates_a_zip_based_workbook_for_both_identity_modes() {
        for identity_mode in [IdentityMode::WithDiscordName, IdentityMode::RealNameOnly] {
            let xlsx = to_xlsx(
                &sample_export(Vec::new()),
                identity_mode,
                &ReportHeader::default(),
            )
            .unwrap();
            // xlsx is a zip archive; a workbook with styles and a sheet is
            // several kilobytes, never a trivial stub.
            assert!(xlsx.starts_with(b"PK"));
            assert!(xlsx.len() > 1_000);
        }
    }

    #[test]
    fn generates_a_workbook_with_a_notices_sheet() {
        let xlsx = to_xlsx(
            &sample_export(vec!["暫定集計".into()]),
            IdentityMode::WithDiscordName,
            &ReportHeader::default(),
        )
        .unwrap();
        assert!(xlsx.starts_with(b"PK"));
        assert!(xlsx.len() > 1_000);
    }
}
