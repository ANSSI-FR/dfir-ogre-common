use std::fmt::Write;

use crate::{
    Error, Metadata, Output, Record, RunConfiguration, RunReport, Value,
    configuration::PluginConfiguration, field::MultiInputContext, field_mapping::FieldParserTree,
    parser::runner,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as enc64};

use pyo3::prelude::*;
use rusqlite::{Connection, OpenFlags};

/// Parses an SQLite database file using the provided query and configuration.
///
/// This function serves as a Python-compatible wrapper for the internal `parse` function.
/// It handles any errors by setting them on the returned `RunReport`.
///
/// # Arguments
/// * `input_file` - Path to the SQLite database file
/// * `configuration` - Run configuration parameters
/// * `metadata` - Metadata associated with the run
/// * `query` - SQL query to execute
/// * `log_before_fail` - Error budget. Parsing stops after `num_errors > log_before_fail`.
///
#[pyfunction]
pub fn parse_sqlite(
    input_file: &str,
    configuration: RunConfiguration,
    plugin_config: PluginConfiguration,
    metadata: Metadata,
    log_before_fail: usize,
) -> RunReport {
    match parse(
        input_file,
        configuration,
        plugin_config,
        metadata,
        log_before_fail,
    ) {
        Ok(run_report) => run_report,
        Err(e) => {
            let mut run_report = RunReport::new();
            run_report.add_error(e.to_string());
            run_report
        }
    }
}

pub fn parse(
    input_file: &str,
    configuration: RunConfiguration,
    plugin_config: PluginConfiguration,
    metadata: Metadata,
    log_before_fail: usize,
) -> Result<RunReport, Error> {
    runner::validate_configuration(&configuration, &plugin_config)?;

    let conn = Connection::open_with_flags(
        immutable_uri(input_file)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    let data_mapping = &plugin_config.get_data_type_mapping(None)?;
    let field_mapping = data_mapping
        .field_mapping
        .clone()
        .ok_or(Error::CannotBeEmpty("FieldMapping".to_owned()))?;

    let query = data_mapping
        .params
        .get("query")
        .cloned()
        .ok_or(Error::ConfigurationError(
            "'query' is not set in the configuration ".to_string(),
        ))?;

    let mut field_parsers = field_mapping.get_field_parser_tree();

    let mut stmt = conn.prepare(&query)?;

    let output = Output::new(configuration, plugin_config, metadata, None)?;

    let column_names: Vec<String> = {
        stmt.column_names()
            .iter()
            .map(|f| f.to_owned().to_owned())
            .collect()
    };
    let mut report = RunReport::new();
    let mut record = Record::new();
    let mut num_row = 0;
    let mut multi_input_context = MultiInputContext::new(field_parsers.multi_input_group_count);

    runner::with_output(output, &mut report, |output, report| {
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            multi_input_context.clear();
            if let Err(err) = process_row(
                output,
                &column_names,
                &mut record,
                row,
                &mut field_parsers,
                &mut multi_input_context,
            ) {
                record.clear();

                if runner::record_error(
                    report,
                    format!("Line {num_row}, error: {err}"),
                    log_before_fail,
                ) {
                    break;
                }
            }
            num_row += 1;
        }
        Ok(())
    });
    Ok(report)
}

// Ogre prepares a separate snapshot when a collected WAL is enabled.
// Opening an input normally can also discover sibling WAL and SHM files.
fn immutable_uri(input: &str) -> Result<String, Error> {
    if input.contains('\0') {
        return Err(Error::ConfigurationError(
            "SQLite input path contains a NUL byte".to_owned(),
        ));
    }

    let mut uri = String::new();
    let suffix = if input.starts_with("file:") {
        let (path, suffix) = input.split_at(input.find(['?', '#']).unwrap_or(input.len()));
        uri.push_str(path);
        suffix
    } else {
        uri.push_str("file:");
        for byte in input.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                uri.push(char::from(byte));
            } else {
                write!(uri, "%{byte:02X}").unwrap();
            }
        }
        ""
    };
    // SQLite uses the first occurrence of a URI parameter.
    uri.push_str("?immutable=1");
    if let Some(query) = suffix.strip_prefix('?') {
        uri.push('&');
        uri.push_str(query);
    } else {
        uri.push_str(suffix);
    }
    Ok(uri)
}

fn process_row(
    output: &mut Output,
    column_names: &[String],
    record: &mut Record,
    row: &rusqlite::Row<'_>,
    field_parsers: &mut FieldParserTree,
    multi_input_context: &mut MultiInputContext,
) -> Result<(), Error> {
    for (pos, name) in column_names.iter().enumerate() {
        let mut parser_opt = field_parsers.get_parser(name);

        match row.get_ref(pos)? {
            rusqlite::types::ValueRef::Null => match &mut parser_opt {
                Some(parser) => parser.set_value(Value::Null(), record)?,
                None => record.add(name, Value::Null()),
            },
            rusqlite::types::ValueRef::Integer(v) => match &mut parser_opt {
                Some(parser) => {
                    parser.parse_with_context(Some(&v.to_string()), record, multi_input_context)?
                }
                None => record.add(name, Value::Int(v)),
            },
            rusqlite::types::ValueRef::Real(v) => match &mut parser_opt {
                Some(parser) => {
                    parser.parse_with_context(Some(&v.to_string()), record, multi_input_context)?
                }
                None => record.add(name, Value::Float(v)),
            },
            rusqlite::types::ValueRef::Text(items) => {
                let converted = String::from_utf8_lossy(items).to_string();
                match &mut parser_opt {
                    Some(parser) => {
                        parser.parse_with_context(Some(&converted), record, multi_input_context)?
                    }
                    None => record.add(name, Value::String(converted)),
                }
            }
            rusqlite::types::ValueRef::Blob(items) => {
                let converted = enc64.encode(items);
                match &mut parser_opt {
                    Some(parser) => {
                        parser.parse_with_context(Some(&converted), record, multi_input_context)?
                    }
                    None => record.add(name, Value::String(converted)),
                }
            }
        };
    }
    output.write(record)
}

#[cfg(test)]
mod tests {

    use std::{collections::HashMap, fs, io::Read, path::Path};

    use crate::{
        Field, FieldMapping, FieldName, OutputConfiguration, Parser,
        configuration::DataTypeMapping, date_util::DateInputCodec,
    };
    use flate2::read::GzDecoder;

    use super::*;

    fn remove_dir_if_exists(path: &Path) {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("failed to remove {}: {error}", path.display()),
        }
    }

    fn sqlite_plugin_config(data_type: &str, query: &str, parser: Parser) -> PluginConfiguration {
        let mut params = HashMap::new();
        params.insert("query".to_owned(), query.to_owned());
        PluginConfiguration {
            plugin: "sqlite-test".to_owned(),
            file_encoding: "UTF_8".to_owned(),
            data_type_configs: vec![DataTypeMapping {
                data_type: data_type.to_owned(),
                description: None,
                default_date_pattern: DateInputCodec::Iso(),
                params,
                timeline: None,
                field_mapping: Some(FieldMapping::new(
                    vec![Field::Single {
                        name: FieldName::new("value".to_owned(), false, None, None, None),
                        parser,
                        default_value: None,
                    }],
                    None,
                )),
                has_primary_key: false,
            }],
        }
    }

    #[test]
    fn sqlite_reader_accepts_literal_paths_and_existing_file_uris() {
        let folder = Path::new(".tmp").join("sqlite_immutable_paths");
        remove_dir_if_exists(&folder);
        fs::create_dir_all(&folder).unwrap();
        let input = folder.join("archive #100% é.sqlite");
        let authoring = folder.join("authoring.sqlite");
        let db = Connection::open(&authoring).unwrap();
        db.execute_batch(concat!(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;",
            "CREATE TABLE items (value TEXT); INSERT INTO items VALUES ('present');",
            "PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO items VALUES ('wal-only');",
        ))
        .unwrap();
        fs::copy(&authoring, &input).unwrap();
        fs::copy(
            folder.join("authoring.sqlite-wal"),
            folder.join("archive #100% é.sqlite-wal"),
        )
        .unwrap();
        let uri = "file:.tmp/sqlite_immutable_paths/archive%20%23100%25%20%C3%A9.sqlite?mode=ro&immutable=0#example";
        let plugin = sqlite_plugin_config("items", "SELECT value FROM items", Parser::String());
        for (label, path) in [("literal", input.to_str().unwrap()), ("uri", uri)] {
            let output = OutputConfiguration::new(
                label.into(),
                folder.display().to_string(),
                "file".into(),
                "jsonl".into(),
                "iso".into(),
                false,
                true,
                Default::default(),
            );
            let report = parse_sqlite(
                path,
                RunConfiguration::new(vec![output], false, None),
                plugin.clone(),
                Metadata::new("host".into()),
                0,
            );
            assert_eq!(report.last_error, None, "{label}");
            assert_eq!(
                report.output_reports[0].file_reports[0].num_lines, 1,
                "{label}"
            );
            assert!(!folder.join("archive #100% é.sqlite-shm").exists());
            let line = fs::read_to_string(folder.join(format!("{label}.items.jsonl"))).unwrap();
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["value"], "present");
        }
        drop(db);
        remove_dir_if_exists(&folder);
    }

    #[test]
    fn test_sqlite() {
        let output_folder = ".tmp";
        let base_file_name = "sqlite_test";
        let targetfile = format!("{output_folder}/{base_file_name}.sqlite.jsonl");

        let paths = fs::read_dir(output_folder).unwrap();

        for path in paths {
            let path_str: String = path.unwrap().path().display().to_string();
            if path_str.starts_with(&targetfile) {
                fs::remove_file(&path_str).unwrap();
            }
        }

        let output_conf = OutputConfiguration::new(
            base_file_name.to_string(),
            ".tmp".to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            false,
            false,
            HashMap::new(),
        );

        let run_config = RunConfiguration::new(vec![output_conf], true, None);

        let xml = fs::read_to_string("test_data/sqlite/sqlite.xml").unwrap();
        let plugin_config = PluginConfiguration::from_str(&xml, None, None).unwrap();

        let report = parse_sqlite(
            "test_data/sqlite/sqlite.db",
            run_config.clone(),
            plugin_config,
            Metadata::new("test".into()),
            0,
        );
        assert_eq!(None, report.last_error);

        let result = &report.output_reports[0];

        let expected_lines = 2;
        assert_eq!(expected_lines, result.file_reports[0].num_lines);

        let jsonl = fs::read_to_string(targetfile).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(expected_lines, lines.len());
        let data = lines[1].as_object().unwrap();

        let path = data.get("name").unwrap().as_str().unwrap();
        assert_eq!(path, "planet");
    }

    #[test]
    fn test_sqlite_timeline() {
        let output_folder = ".tmp";
        let base_file_name = "sqlite_activity_test";
        let targetfile = format!("{output_folder}/{base_file_name}.activity_cache.jsonl");

        let paths = fs::read_dir(output_folder).unwrap();

        for path in paths {
            let path_str: String = path.unwrap().path().display().to_string();
            if path_str.starts_with(&targetfile) {
                fs::remove_file(&path_str).unwrap();
            }
        }

        let output_conf = OutputConfiguration::new(
            base_file_name.to_string(),
            ".tmp".to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            true,
            false,
            HashMap::new(),
        );

        let run_config = RunConfiguration::new(vec![output_conf], true, None);

        let xml = fs::read_to_string("test_data/sqlite/activities_cache.xml").unwrap();
        let plugin_config = PluginConfiguration::from_str(&xml, None, None).unwrap();

        let report = parse_sqlite(
            "test_data/sqlite/activities_cache.db",
            run_config.clone(),
            plugin_config,
            Metadata::new("test".into()),
            0,
        );
        assert_eq!(None, report.last_error);

        let result = &report.output_reports[0];

        let expected_lines = 51;
        assert_eq!(expected_lines, result.file_reports[0].num_lines);

        let jsonl = fs::read_to_string(targetfile).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(expected_lines, lines.len());
        let data = lines[3].as_object().unwrap();

        let additional_description = data
            .get("additional_description")
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(
            additional_description,
            "app_activity_id: default$windows.data.input.devices.pensyncedsettings|windows.data.input.devices.pensyncedsettings - payload: UTBJQkFBSUJBQT09"
        );
    }

    #[test]
    fn sqlite_parser_stops_after_error_budget_is_exceeded() {
        let output_folder = Path::new(".tmp").join("sqlite_error_budget");
        remove_dir_if_exists(&output_folder);
        fs::create_dir_all(&output_folder).unwrap();
        let db_path = output_folder.join("budget.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("CREATE TABLE events (value TEXT)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO events (value) VALUES ('1'), ('bad-one'), ('bad-two'), ('4')",
            [],
        )
        .unwrap();
        drop(conn);

        let output_conf = OutputConfiguration::new(
            "budget".to_string(),
            output_folder.display().to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            false,
            true,
            HashMap::new(),
        );
        let run_config = RunConfiguration::new(vec![output_conf], true, None);
        let mut params = HashMap::new();
        params.insert("query".to_owned(), "SELECT value FROM events".to_owned());
        let plugin_config = PluginConfiguration {
            plugin: "sqlite-test".to_string(),
            file_encoding: "UTF_8".to_string(),
            data_type_configs: vec![DataTypeMapping {
                data_type: "budget".to_string(),
                description: None,
                default_date_pattern: DateInputCodec::Iso(),
                params,
                timeline: None,
                field_mapping: Some(FieldMapping::new(
                    vec![Field::Single {
                        name: FieldName::new("value".to_owned(), false, None, None, None),
                        parser: Parser::Int(),
                        default_value: None,
                    }],
                    None,
                )),
                has_primary_key: false,
            }],
        };

        let report = parse_sqlite(
            db_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
            1,
        );

        assert_eq!(report.num_errors, 2);
        assert!(report.last_error.as_ref().unwrap().contains("Line 2"));
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);
        let jsonl = fs::read_to_string(output_folder.join("budget.budget.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["value"], 1);

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn sqlite_parser_does_not_create_a_missing_input_database() {
        let output_folder = Path::new(".tmp").join("sqlite_missing_input");
        remove_dir_if_exists(&output_folder);
        fs::create_dir_all(&output_folder).unwrap();
        let missing_path = output_folder.join("missing.db");

        let output_conf = OutputConfiguration::new(
            "missing".to_owned(),
            output_folder.display().to_string(),
            "file".to_owned(),
            "jsonl".to_owned(),
            "iso".to_owned(),
            false,
            true,
            HashMap::new(),
        );
        let result = parse(
            missing_path.to_str().unwrap(),
            RunConfiguration::new(vec![output_conf], true, None),
            sqlite_plugin_config("missing", "SELECT value FROM events", Parser::String()),
            Metadata::new("test".into()),
            0,
        );

        assert!(matches!(result, Err(Error::Sqlite(_))));
        assert!(!missing_path.exists());
        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn sqlite_parser_rejects_writes_and_preserves_source_data() {
        let output_folder = Path::new(".tmp").join("sqlite_read_only");
        remove_dir_if_exists(&output_folder);
        fs::create_dir_all(&output_folder).unwrap();
        let db_path = output_folder.join("source.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("CREATE TABLE events (value TEXT)", [])
            .unwrap();
        conn.execute("INSERT INTO events (value) VALUES ('original')", [])
            .unwrap();
        drop(conn);

        let output_conf = OutputConfiguration::new(
            "readonly".to_owned(),
            output_folder.display().to_string(),
            "file".to_owned(),
            "jsonl".to_owned(),
            "iso".to_owned(),
            false,
            true,
            HashMap::new(),
        );
        let mut params = HashMap::new();
        params.insert(
            "query".to_owned(),
            "UPDATE events SET value = 'changed' RETURNING value".to_owned(),
        );
        let plugin_config = PluginConfiguration {
            plugin: "sqlite-test".to_owned(),
            file_encoding: "UTF_8".to_owned(),
            data_type_configs: vec![DataTypeMapping {
                data_type: "readonly".to_owned(),
                description: None,
                default_date_pattern: DateInputCodec::Iso(),
                params,
                timeline: None,
                field_mapping: Some(FieldMapping::new(
                    vec![Field::Single {
                        name: FieldName::new("value".to_owned(), false, None, None, None),
                        parser: Parser::String(),
                        default_value: None,
                    }],
                    None,
                )),
                has_primary_key: false,
            }],
        };

        let report = parse(
            db_path.to_str().unwrap(),
            RunConfiguration::new(vec![output_conf], true, None),
            plugin_config,
            Metadata::new("test".into()),
            0,
        )
        .unwrap();

        assert_eq!(report.num_errors, 1);
        assert!(report.last_error.as_deref().unwrap().contains("readonly"));
        assert_eq!(report.output_reports.len(), 1);
        let conn = Connection::open(&db_path).unwrap();
        let value: String = conn
            .query_row("SELECT value FROM events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "original");

        drop(conn);
        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn sqlite_runtime_error_still_finalizes_partial_gzip_output() {
        let output_folder = Path::new(".tmp").join("sqlite_finalize_on_error");
        remove_dir_if_exists(&output_folder);
        fs::create_dir_all(&output_folder).unwrap();
        let db_path = output_folder.join("source.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute("CREATE TABLE events (id INTEGER)", [])
            .unwrap();
        conn.execute("INSERT INTO events (id) VALUES (1), (2)", [])
            .unwrap();
        drop(conn);

        let output_conf = OutputConfiguration::new(
            "partial".to_owned(),
            output_folder.display().to_string(),
            "gzip".to_owned(),
            "jsonl".to_owned(),
            "iso".to_owned(),
            false,
            true,
            HashMap::new(),
        );
        let query = "SELECT CASE id WHEN 1 THEN 'first' ELSE abs(-9223372036854775808) END AS value FROM events";

        let report = parse(
            db_path.to_str().unwrap(),
            RunConfiguration::new(vec![output_conf], true, None),
            sqlite_plugin_config("partial", query, Parser::String()),
            Metadata::new("test".into()),
            0,
        )
        .unwrap();

        assert_eq!(report.num_errors, 1);
        assert!(report.last_error.as_deref().unwrap().contains("overflow"));
        assert_eq!(report.output_reports.len(), 1);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);

        let gzip_path = output_folder.join("partial.partial.jsonl.gz");
        let mut decoded = String::new();
        GzDecoder::new(fs::File::open(gzip_path).unwrap())
            .read_to_string(&mut decoded)
            .unwrap();
        let lines: Vec<serde_json::Value> = decoded
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["value"], "first");

        remove_dir_if_exists(&output_folder);
    }
}
