//! Parses the member CSV used for bulk profile registration: each row links
//! a display name, a Discord user ID and a school year (`学年`).
//!
//! The parser accepts UTF-8 (with or without BOM), quoted fields and CRLF or
//! LF line endings. Header names are matched against Japanese and English
//! aliases. Invalid rows never abort the whole file: they are reported with
//! their line number so an administrator can fix and re-upload them.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileCsvRow {
    pub user_id: i64,
    pub real_name: String,
    pub school_year: i64,
    pub department_course: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileCsvError {
    /// 1-based line number in the uploaded file where the row starts.
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedProfileCsv {
    pub rows: Vec<ProfileCsvRow>,
    pub errors: Vec<ProfileCsvError>,
}

const NAME_HEADERS: &[&str] = &["名前", "氏名", "本名", "name", "real_name", "realname"];
const ID_HEADERS: &[&str] = &[
    "discordid",
    "discord_id",
    "discord",
    "ユーザーid",
    "ユーザーＩＤ",
    "userid",
    "user_id",
    "id",
];
const YEAR_HEADERS: &[&str] = &["学年", "school_year", "schoolyear", "年"];
const DEPARTMENT_HEADERS: &[&str] = &[
    "学科・コース",
    "学科コース",
    "学科",
    "コース",
    "department_course",
    "department",
    "course",
];

fn normalize_header(cell: &str) -> String {
    cell.trim()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != '　')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn find_column(headers: &[String], aliases: &[&str]) -> Option<usize> {
    let normalized: Vec<String> = aliases.iter().map(|a| normalize_header(a)).collect();
    headers
        .iter()
        .position(|header| normalized.contains(header))
}

/// Splits CSV text into records, honouring quoted fields. Returns each
/// record with the 1-based line number at which it starts.
///
/// Quoting follows RFC 4180 strictly: a double quote may only open a field
/// at its first character, a quoted field ends at its closing quote
/// (a doubled quote inside is a literal quote), and only a comma, line
/// ending, or padding spaces may follow a closing quote. A quote anywhere
/// else, or a quoted field that is never closed, makes the whole record an
/// error instead of being silently reinterpreted.
fn records(text: &str) -> Vec<(usize, Result<Vec<String>, String>)> {
    #[derive(PartialEq)]
    enum State {
        FieldStart,
        Unquoted,
        Quoted,
        AfterQuote,
    }

    let mut output: Vec<(usize, Result<Vec<String>, String>)> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut state = State::FieldStart;
    let mut error: Option<String> = None;
    let mut line = 1_usize;
    let mut record_line = 1_usize;
    let mut chars = text.chars().peekable();
    let mut touched = false;

    fn end_field(record: &mut Vec<String>, field: &mut String, state: &mut State) {
        record.push(std::mem::take(field));
        *state = State::FieldStart;
    }

    while let Some(character) = chars.next() {
        let is_newline = character == '\r' || character == '\n';
        if is_newline && state != State::Quoted {
            if character == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            line += 1;
            end_field(&mut record, &mut field, &mut state);
            let finished = std::mem::take(&mut record);
            output.push((
                record_line,
                match error.take() {
                    Some(message) => Err(message),
                    None => Ok(finished),
                },
            ));
            record_line = line;
            touched = false;
            continue;
        }
        touched = true;
        match state {
            State::FieldStart => match character {
                '"' => state = State::Quoted,
                ',' => end_field(&mut record, &mut field, &mut state),
                _ => {
                    field.push(character);
                    state = State::Unquoted;
                }
            },
            State::Unquoted => match character {
                '"' => {
                    if error.is_none() {
                        error = Some("引用符はフィールドの先頭でのみ使用できる".to_owned());
                    }
                    field.push(character);
                }
                ',' => end_field(&mut record, &mut field, &mut state),
                _ => field.push(character),
            },
            State::Quoted => match character {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => state = State::AfterQuote,
                '\n' => {
                    line += 1;
                    field.push(character);
                }
                _ => field.push(character),
            },
            State::AfterQuote => match character {
                ',' => end_field(&mut record, &mut field, &mut state),
                ' ' | '\t' => {}
                _ => {
                    if error.is_none() {
                        error = Some("引用符を閉じた後に文字が続いている".to_owned());
                    }
                    field.push(character);
                }
            },
        }
    }
    if state == State::Quoted && error.is_none() {
        error = Some("引用符が閉じられていない".to_owned());
    }
    if touched || !field.is_empty() || !record.is_empty() || error.is_some() {
        record.push(field);
        output.push((
            record_line,
            match error {
                Some(message) => Err(message),
                None => Ok(record),
            },
        ));
    }
    output
}

fn normalize_digits(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// Parses a school-year cell: `2`, `2年` and full-width digits are accepted.
pub fn parse_school_year(cell: &str) -> Option<i64> {
    let normalized = normalize_digits(cell.trim());
    let digits = normalized.strip_suffix('年').unwrap_or(&normalized).trim();
    let year: i64 = digits.parse().ok()?;
    (1..=12).contains(&year).then_some(year)
}

/// Parses a Discord user ID cell as a positive snowflake-sized integer.
pub fn parse_user_id(cell: &str) -> Option<i64> {
    let normalized = normalize_digits(cell.trim());
    if normalized.is_empty() || !normalized.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let id: i64 = normalized.parse().ok()?;
    (id > 0).then_some(id)
}

/// Parses the whole file. A missing required header or undecodable input is
/// a fatal `Err`; row-level problems are collected in `errors`.
pub fn parse_profile_csv(bytes: &[u8]) -> Result<ParsedProfileCsv, String> {
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| "CSVはUTF-8で保存してほしい（Excelでは「CSV UTF-8」を選ぶ）".to_string())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let all = records(text);
    let Some((_, header)) = all.first() else {
        return Err("CSVが空である".into());
    };
    let header = match header {
        Ok(header) => header,
        Err(message) => return Err(format!("見出し行のCSV構文が不正である: {message}")),
    };
    let headers: Vec<String> = header.iter().map(|cell| normalize_header(cell)).collect();
    let name_column = find_column(&headers, NAME_HEADERS)
        .ok_or_else(|| "名前の列（名前／氏名／name）が見つからない".to_string())?;
    let id_column = find_column(&headers, ID_HEADERS)
        .ok_or_else(|| "Discord IDの列（Discord ID／discord_id）が見つからない".to_string())?;
    let year_column = find_column(&headers, YEAR_HEADERS)
        .ok_or_else(|| "学年の列（学年／school_year）が見つからない".to_string())?;
    // Department/course is optional so CSVs created before it existed keep working.
    let department_column = find_column(&headers, DEPARTMENT_HEADERS);

    let mut parsed = ParsedProfileCsv::default();
    let mut seen: Vec<i64> = Vec::new();
    for (line, record) in all.iter().skip(1) {
        let record = match record {
            Ok(record) => record,
            Err(message) => {
                parsed.errors.push(ProfileCsvError {
                    line: *line,
                    message: format!("CSV構文が不正である: {message}"),
                });
                continue;
            }
        };
        if record.iter().all(|cell| cell.trim().is_empty()) {
            continue;
        }
        // A row whose cell count differs from the header's would shift
        // values into the wrong columns if missing cells were silently
        // read as empty, so it is rejected as a whole. This is about the
        // row's shape only: a present-but-empty cell (for example an empty
        // department/course) stays valid, and the legacy header without a
        // department/course column simply defines a shorter row.
        if record.len() != header.len() {
            parsed.errors.push(ProfileCsvError {
                line: *line,
                message: format!(
                    "列数が見出し（{}列）と一致しない（{}列）",
                    header.len(),
                    record.len()
                ),
            });
            continue;
        }
        let cell = |column: usize| record.get(column).map(|value| value.trim()).unwrap_or("");
        let fail = |parsed: &mut ParsedProfileCsv, message: &str| {
            parsed.errors.push(ProfileCsvError {
                line: *line,
                message: message.into(),
            });
        };
        let Some(user_id) = parse_user_id(cell(id_column)) else {
            fail(&mut parsed, "Discord IDが数値ではない");
            continue;
        };
        if seen.contains(&user_id) {
            fail(&mut parsed, "Discord IDが重複している");
            continue;
        }
        let real_name = cell(name_column);
        if real_name.is_empty() || real_name.chars().count() > 100 {
            fail(&mut parsed, "名前が空、または100文字を超えている");
            continue;
        }
        // NUL bytes pass the parser but are rejected by the database,
        // which would abort the whole batch transaction and roll back
        // valid rows with it. Reject them here so the row is reported
        // like any other invalid row instead (#39).
        if real_name.contains('\0') {
            fail(&mut parsed, "名前に使用できない文字（NUL）が含まれている");
            continue;
        }
        let Some(school_year) = parse_school_year(cell(year_column)) else {
            fail(&mut parsed, "学年は1から12の整数で指定してほしい");
            continue;
        };
        let department_course = department_column
            .map(cell)
            .filter(|value| !value.is_empty());
        if department_course.is_some_and(|value| value.chars().count() > 100) {
            fail(&mut parsed, "学科・コースが100文字を超えている");
            continue;
        }
        if department_course.is_some_and(|value| value.contains('\0')) {
            fail(
                &mut parsed,
                "学科・コースに使用できない文字（NUL）が含まれている",
            );
            continue;
        }
        seen.push(user_id);
        parsed.rows.push(ProfileCsvRow {
            user_id,
            real_name: real_name.to_owned(),
            school_year,
            department_course: department_course.map(str::to_owned),
        });
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_japanese_headers_quoted_names_and_year_suffixes() {
        let csv = "名前,Discord ID,学年\r\n\"山田,太郎\",123456789012345678,2年\n佐藤花子,234567890123456789,３\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert!(parsed.errors.is_empty());
        assert_eq!(
            parsed.rows,
            [
                ProfileCsvRow {
                    user_id: 123456789012345678,
                    real_name: "山田,太郎".into(),
                    school_year: 2,
                    department_course: None,
                },
                ProfileCsvRow {
                    user_id: 234567890123456789,
                    real_name: "佐藤花子".into(),
                    school_year: 3,
                    department_course: None,
                },
            ]
        );
    }

    #[test]
    fn quote_inside_an_unquoted_field_is_a_syntax_error() {
        // Regression test for #39: this used to be read as user id 1234.
        let csv = "名前,Discord ID,学年\n山田,12\"34\",2\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert!(parsed.rows.is_empty());
        assert_eq!(parsed.errors.len(), 1);
        assert_eq!(parsed.errors[0].line, 2);
        assert!(parsed.errors[0].message.contains("引用符"));
    }

    #[test]
    fn unterminated_quote_is_a_syntax_error() {
        let csv = "名前,Discord ID,学年\n\"山田太郎,123,2\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert!(parsed.rows.is_empty());
        assert_eq!(parsed.errors.len(), 1);
        assert!(parsed.errors[0].message.contains("閉じられていない"));
    }

    #[test]
    fn characters_after_a_closing_quote_are_a_syntax_error() {
        let csv = "名前,Discord ID,学年\n\"山田\"太郎,123,2\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert!(parsed.rows.is_empty());
        assert_eq!(parsed.errors.len(), 1);
    }

    #[test]
    fn escaped_quotes_and_embedded_commas_still_parse() {
        let csv = "名前,Discord ID,学年\n\"山田\"\"太郎\",123,2\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.rows[0].real_name, "山田\"太郎");
    }

    #[test]
    fn parses_english_headers_with_bom() {
        let csv = "\u{feff}name,discord_id,school_year\nAlice,111,1\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].school_year, 1);
    }

    #[test]
    fn invalid_rows_are_reported_with_line_numbers_and_valid_rows_survive() {
        let csv = "名前,Discord ID,学年\n\
                   山田太郎,abc,2\n\
                   ,222,2\n\
                   佐藤花子,333,13\n\
                   鈴木一郎,444,4\n\
                   高橋健,444,1\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].real_name, "鈴木一郎");
        let lines: Vec<usize> = parsed.errors.iter().map(|error| error.line).collect();
        assert_eq!(lines, [2, 3, 4, 6]);
    }

    #[test]
    fn department_course_column_is_optional_and_parsed_when_present() {
        let csv = "名前,Discord ID,学年,学科・コース\n山田太郎,111,2,理工学部 機械科学コース\n佐藤花子,222,3,\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert!(parsed.errors.is_empty());
        assert_eq!(
            parsed.rows[0].department_course.as_deref(),
            Some("理工学部 機械科学コース")
        );
        assert_eq!(parsed.rows[1].department_course, None);
    }

    #[test]
    fn nul_in_name_or_department_is_rejected_before_any_database_write() {
        // The valid row must survive: NUL rows are input-validation
        // exclusions, not a reason to roll back the whole batch (#39).
        let csv = "名前,Discord ID,学年,学科・コース\n\
                   山田\u{0}太郎,111,2,機械科学コース\n\
                   佐藤花子,222,3,情報\u{0}コース\n\
                   鈴木一郎,333,4,機械科学コース\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].real_name, "鈴木一郎");
        let lines: Vec<usize> = parsed.errors.iter().map(|error| error.line).collect();
        assert_eq!(lines, [2, 3]);
        assert!(
            parsed
                .errors
                .iter()
                .all(|error| error.message.contains("NUL"))
        );
    }

    #[test]
    fn column_count_mismatch_is_reported_with_its_line_number() {
        // Too few cells (the school year would be read from the wrong
        // position) and too many cells are both rejected; well-formed
        // rows around them survive.
        let csv = "名前,Discord ID,学年\n\
                   山田太郎,111\n\
                   佐藤花子,222,3,余分な列\n\
                   鈴木一郎,333,4\n";
        let parsed = parse_profile_csv(csv.as_bytes()).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.rows[0].real_name, "鈴木一郎");
        let lines: Vec<usize> = parsed.errors.iter().map(|error| error.line).collect();
        assert_eq!(lines, [2, 3]);
        assert!(
            parsed
                .errors
                .iter()
                .all(|error| error.message.contains("列数"))
        );
    }

    #[test]
    fn missing_headers_and_non_utf8_are_fatal() {
        assert!(parse_profile_csv("名前,学年\n山田,2\n".as_bytes()).is_err());
        assert!(parse_profile_csv(&[0x82, 0xa0]).is_err());
        assert!(parse_profile_csv("".as_bytes()).is_err());
    }
}
