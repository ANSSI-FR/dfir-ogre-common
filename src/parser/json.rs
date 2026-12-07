use std::io::{BufRead, BufReader, Read};
use std::{fs::File, path::Path};

use crate::field_mapping::ParserType;
use crate::{
    Error, FieldParser, FieldParserTree, Metadata, Output, Parser, Record, RunConfiguration,
    RunReport, Value,
    configuration::PluginConfiguration,
    field::{Field, MultiInputContext},
    parser::runner,
};

use pyo3::prelude::*;
use serde_json::{Map, Value as JsonValue};

#[pyfunction]
pub fn parse_json(
    input_file: &str,
    run_config: RunConfiguration,
    plugin_config: PluginConfiguration,
    metadata: Metadata,
) -> RunReport {
    match parse_json_internal(input_file, run_config, plugin_config, metadata) {
        Ok(run_report) => run_report,
        Err(e) => {
            let mut run_report = RunReport::new();
            run_report.add_error(e.to_string());
            run_report
        }
    }
}

#[pyfunction]
pub fn parse_jsonl(
    input_file: &str,
    run_config: RunConfiguration,
    plugin_config: PluginConfiguration,
    metadata: Metadata,
) -> RunReport {
    match parse_jsonl_internal(input_file, run_config, plugin_config, metadata) {
        Ok(run_report) => run_report,
        Err(e) => {
            let mut run_report = RunReport::new();
            run_report.add_error(e.to_string());
            run_report
        }
    }
}

fn parse_json_internal(
    input_file: &str,
    run_config: RunConfiguration,
    plugin_config: PluginConfiguration,
    metadata: Metadata,
) -> Result<RunReport, Error> {
    runner::validate_configuration(&run_config, &plugin_config)?;

    let mut file_handle = File::open(Path::new(input_file))
        .map_err(|e| Error::FileRead(input_file.to_string(), e.to_string()))?;

    let mut jon_str = String::new();
    file_handle.read_to_string(&mut jon_str)?;

    let json: JsonValue = serde_json::from_str(&jon_str)?;

    let mut report = RunReport::new();
    let data_type_config = &plugin_config.get_data_type_mapping(None)?;
    let mut parser_tree = data_type_config
        .field_mapping
        .as_ref()
        .ok_or(Error::ConfigurationError(
            "There is no field mapping in the configuration".to_string(),
        ))?
        .get_field_parser_tree();
    let output = Output::new(run_config, plugin_config, metadata, None)?;
    let mut multi_input_context = MultiInputContext::new(parser_tree.multi_input_group_count);

    runner::with_output(output, &mut report, |output, _report| {
        parse(
            json,
            &mut Record::new(),
            output,
            &mut parser_tree,
            &mut multi_input_context,
        )
    });
    Ok(report)
}

fn parse_jsonl_internal(
    input_file: &str,
    run_config: RunConfiguration,
    plugin_config: PluginConfiguration,
    metadata: Metadata,
) -> Result<RunReport, Error> {
    runner::validate_configuration(&run_config, &plugin_config)?;

    let data_type_config = &plugin_config.get_data_type_mapping(None)?;
    let mut parser_tree = data_type_config
        .field_mapping
        .as_ref()
        .ok_or(Error::ConfigurationError(
            "There is no field mapping in the configuration".to_string(),
        ))?
        .get_field_parser_tree();

    let file_handle = File::open(Path::new(input_file))
        .map_err(|e| Error::FileRead(input_file.to_string(), e.to_string()))?;

    let reader = BufReader::new(file_handle);
    let output = Output::new(run_config, plugin_config, metadata, None)?;

    let mut report = RunReport::new();
    let mut record = Record::new();
    let mut multi_input_context = MultiInputContext::new(parser_tree.multi_input_group_count);
    runner::with_output(output, &mut report, |output, report| {
        for (line_number, line) in reader.lines().enumerate() {
            multi_input_context.clear();
            match line {
                Ok(line) => {
                    let json: Result<JsonValue, serde_json::Error> = serde_json::from_str(&line);
                    match json {
                        Ok(json) => {
                            if let Err(error) = parse(
                                json,
                                &mut record,
                                output,
                                &mut parser_tree,
                                &mut multi_input_context,
                            ) {
                                report.add_error(format!("Line {}: {error}", line_number + 1));
                            }
                        }
                        Err(error) => {
                            report.add_error(format!("Line {}: {error}", line_number + 1))
                        }
                    }
                }
                Err(error) => report.add_error(format!("Line {}: {error}", line_number + 1)),
            }
            record.clear();
        }
        Ok(())
    });
    Ok(report)
}

fn parse(
    json: JsonValue,
    record: &mut Record,
    output: &mut Output,
    parser_tree: &mut FieldParserTree,
    multi_input_context: &mut MultiInputContext,
) -> Result<(), Error> {
    let parse_unknown = if let Some(Parser::Ignore()) = parser_tree.default_parser {
        false
    } else {
        !parser_tree.ignore_parsing
    };

    let JsonValue::Object(map) = json else {
        return Err(Error::JsonNotAnObject("JSON value".to_owned()));
    };

    parse_json_object(
        map,
        Some(parser_tree),
        parse_unknown,
        record,
        multi_input_context,
    )?;
    output.write(record)
}

fn field_matches_parser(
    field: &Field,
    input_name: &str,
    matches: impl Fn(&Parser) -> bool + Copy,
) -> bool {
    match field {
        Field::Single { parser, .. } => matches(parser),
        Field::Array(field) => field_matches_parser(&field.0, input_name, matches),
        Field::Multi(group) => group.input_fields.iter().any(|field| {
            field.input_names().iter().any(|name| name == input_name)
                && field_matches_parser(field, input_name, matches)
        }),
        Field::Object { .. } => false,
    }
}

fn parses_numeric_date(parser: &Parser) -> bool {
    use crate::DateInputCodec;

    matches!(
        parser,
        Parser::DateTime(
            DateInputCodec::FileTime()
                | DateInputCodec::Timestamp()
                | DateInputCodec::TimestampHex()
                | DateInputCodec::TimestampMs()
                | DateInputCodec::TimestampNs()
        )
    )
}

fn field_parses_json_value(field: &Field, input_name: &str, value: &JsonValue) -> bool {
    field_matches_parser(field, input_name, |parser| {
        parser.requires_checked_integer() || (value.is_number() && parses_numeric_date(parser))
    })
}

fn parse_mapped_field(
    input_name: &str,
    value: &JsonValue,
    parser_tree: &FieldParserTree,
    parse_unknown: bool,
    record: &mut Record,
    multi_input_context: &mut MultiInputContext,
) -> Result<bool, Error> {
    match parser_tree.parsers.get(input_name) {
        Some(ParserType::Field { parser }) => {
            if let JsonValue::String(value) = value {
                parser.parse_with_context(Some(value), record, multi_input_context)?;
                return Ok(true);
            }
            if parser
                .fields
                .iter()
                .any(|field| field_parses_json_value(field, input_name, value))
            {
                for field in &parser.fields {
                    if field_parses_json_value(field, input_name, value)
                        && (!value.is_null() || matches!(field, Field::Multi(_)))
                    {
                        let input = (!value.is_null()).then(|| value.to_string());
                        field.parse_with_context(
                            input_name,
                            input.as_deref(),
                            record,
                            multi_input_context,
                        )?;
                    } else if let Some(native) = get_values(
                        input_name,
                        value.clone(),
                        Some(parser_tree),
                        parse_unknown,
                        multi_input_context,
                    )? {
                        field.set_value(native, record)?;
                    }
                }
                return Ok(true);
            }
            Ok(false)
        }
        Some(ParserType::Array { field }) => {
            let ParserType::Field { parser } = field.0.as_ref() else {
                return Ok(false);
            };
            let integer = parser.fields.iter().any(|field| {
                field_matches_parser(field, input_name, Parser::requires_checked_integer)
            });
            let JsonValue::Array(values) = value else {
                if integer && !value.is_null() {
                    return Err(Error::ValueTypeInvalid(
                        input_name.to_owned(),
                        "Array".to_owned(),
                    ));
                }
                return Ok(false);
            };
            if parser.fields.len() == 1
                && !integer
                && !field_matches_parser(&parser.fields[0], input_name, parses_numeric_date)
            {
                return Ok(false);
            }
            for field in &parser.fields {
                let mut parsed = Vec::with_capacity(values.len());
                for value in values {
                    let item = match value {
                        JsonValue::Null => Ok(Some(Value::Null())),
                        JsonValue::String(value) => field.get_value(Some(value)),
                        value if field_parses_json_value(field, input_name, value) => {
                            field.get_value(Some(&value.to_string()))
                        }
                        value => get_values(
                            input_name,
                            value.clone(),
                            Some(parser_tree),
                            parse_unknown,
                            multi_input_context,
                        ),
                    }
                    .map_err(|error| Error::ParseField(input_name.to_owned(), error.to_string()))?;
                    if let Some(item) = item {
                        parsed.push(item);
                    }
                }
                field.set_value(Value::Array(parsed), record)?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn mapped_array_field_parser<'a>(
    input_name: &str,
    parser_tree: Option<&'a FieldParserTree>,
) -> Option<&'a FieldParser> {
    match parser_tree.and_then(|tree| tree.parsers.get(input_name)) {
        Some(ParserType::Array { field }) => match field.0.as_ref() {
            ParserType::Field { parser } => Some(parser),
            _ => None,
        },
        _ => None,
    }
}

pub fn parse_json_object(
    json: Map<String, JsonValue>,
    parser_tree: Option<&FieldParserTree>,
    parse_unknown: bool,
    record: &mut Record,
    multi_input_context: &mut MultiInputContext,
) -> Result<(), Error> {
    for (name, json_value) in json {
        match parser_tree {
            Some(p_tree) => {
                if !parse_unknown && !p_tree.parsers.contains_key(&name) {
                    continue;
                }

                if parse_mapped_field(
                    &name,
                    &json_value,
                    p_tree,
                    parse_unknown,
                    record,
                    multi_input_context,
                )? {
                    continue;
                }

                let value_opt = get_values(
                    &name,
                    json_value,
                    Some(p_tree),
                    parse_unknown,
                    multi_input_context,
                )?;
                if let Some(value) = value_opt {
                    p_tree.set_field_value(&name, value, record)?;
                }
            }
            None => {
                if parse_unknown {
                    let value_opt = get_values(
                        &name,
                        json_value,
                        parser_tree,
                        parse_unknown,
                        multi_input_context,
                    )?;
                    if let Some(value) = value_opt {
                        record.add(&name, value);
                    }
                }
            }
        };
    }

    Ok(())
}

fn get_values(
    input_name: &str,
    json: JsonValue,
    parser_tree: Option<&FieldParserTree>,
    parse_unknown: bool,
    multi_input_context: &mut MultiInputContext,
) -> Result<Option<Value>, Error> {
    let value = match json {
        JsonValue::Null => Some(Value::Null()),
        JsonValue::String(s) => Some(Value::String(s)),
        JsonValue::Bool(b) => Some(Value::Bool(b)),
        JsonValue::Number(number) => {
            if number.is_f64() {
                Some(Value::Float(number.as_f64().ok_or_else(|| {
                    Error::FieldParserError("f64".into(), input_name.into())
                })?))
            } else if number.is_i64() {
                Some(Value::Int(number.as_i64().ok_or_else(|| {
                    Error::FieldParserError("i64".into(), input_name.into())
                })?))
            } else if number.is_u64() {
                Some(Value::UInt(number.as_u64().ok_or_else(|| {
                    Error::FieldParserError("u64".into(), input_name.into())
                })?))
            } else {
                None
            }
        }
        JsonValue::Array(values) => {
            let array_parser = mapped_array_field_parser(input_name, parser_tree);
            let mut val_array = Vec::with_capacity(values.len());
            for json_value in values {
                let value_opt = match (json_value, array_parser) {
                    (JsonValue::String(value), Some(parser)) => {
                        parser.parse_into_value(Some(&value))?
                    }
                    (json_value, _) => get_values(
                        input_name,
                        json_value,
                        parser_tree,
                        parse_unknown,
                        multi_input_context,
                    )?,
                };
                if let Some(value) = value_opt {
                    val_array.push(value);
                }
            }
            Some(Value::Array(val_array))
        }
        JsonValue::Object(map) => match parser_tree {
            Some(parser_tree) => match parser_tree.parsers.get(input_name) {
                Some(parser) => match parser {
                    ParserType::Array { field } => match field.0.as_ref() {
                        ParserType::Object { field_parsers } => {
                            let mut record = Record::with_capacity(map.len());
                            let mut element_context =
                                MultiInputContext::new(field_parsers.multi_input_group_count);
                            parse_json_object(
                                map,
                                Some(field_parsers),
                                parse_unknown,
                                &mut record,
                                &mut element_context,
                            )?;
                            Some(Value::Object(record))
                        }
                        _ => None,
                    },
                    ParserType::Object { field_parsers } => {
                        let mut record = Record::with_capacity(map.len());
                        parse_json_object(
                            map,
                            Some(field_parsers),
                            parse_unknown,
                            &mut record,
                            multi_input_context,
                        )?;
                        Some(Value::Object(record))
                    }
                    _ => None,
                },
                None => {
                    if parse_unknown {
                        let mut record = Record::with_capacity(map.len());
                        parse_json_object(
                            map,
                            None,
                            parse_unknown,
                            &mut record,
                            multi_input_context,
                        )?;
                        Some(Value::Object(record))
                    } else {
                        None
                    }
                }
            },
            None => {
                if parse_unknown {
                    let mut record = Record::with_capacity(map.len());
                    parse_json_object(map, None, parse_unknown, &mut record, multi_input_context)?;
                    Some(Value::Object(record))
                } else {
                    None
                }
            }
        },
    };
    Ok(value)
}
#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::{Path, PathBuf},
    };

    use crate::{
        DateInputCodec, Field, FieldMapping, FieldName, OutputConfiguration, Parser,
        configuration::DataTypeMapping,
        field::{ArrayField, MultiInputField, MultiParser},
    };

    use super::*;

    fn remove_dir_if_exists(path: &Path) {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("failed to remove {}: {error}", path.display()),
        }
    }

    fn test_folder(name: &str) -> PathBuf {
        let path = Path::new(".tmp").join(name);
        remove_dir_if_exists(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn output_conf(base_file_name: &str, output_folder: &Path) -> OutputConfiguration {
        OutputConfiguration::new(
            base_file_name.to_string(),
            output_folder.display().to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            false,
            true,
            HashMap::new(),
        )
    }

    fn json_plugin_config(data_type: &str, field_mapping: FieldMapping) -> PluginConfiguration {
        PluginConfiguration {
            plugin: "json-test".to_string(),
            file_encoding: "UTF_8".to_string(),
            data_type_configs: vec![DataTypeMapping {
                data_type: data_type.to_string(),
                description: None,
                default_date_pattern: DateInputCodec::Iso(),
                params: HashMap::new(),
                timeline: None,
                field_mapping: Some(field_mapping),
                has_primary_key: false,
            }],
        }
    }

    fn simple_event_mapping() -> FieldMapping {
        FieldMapping::new(
            vec![Field::Single {
                name: FieldName::new("event".to_owned(), false, None, None, None),
                parser: Parser::String(),
                default_value: None,
            }],
            None,
        )
    }

    fn parse_integer_mapping(input: &str, fields: &str) -> Result<Record, Error> {
        let xml = format!(
            r#"<plugin parser="Json"><mapping data_type="integers"><fields>{fields}</fields></mapping></plugin>"#
        );
        let configuration = PluginConfiguration::from_str(&xml, None, None).unwrap();
        let tree = configuration.get_parsers(None).unwrap();
        let json: JsonValue = serde_json::from_str(input).unwrap();
        let mut record = Record::new();
        parse_json_object(
            json.as_object().unwrap().clone(),
            Some(&tree),
            true,
            &mut record,
            &mut MultiInputContext::new(tree.multi_input_group_count),
        )?;
        Ok(record)
    }

    #[test]
    fn uint_json_scalar_mapping_checks_native_values() {
        let fields = r#"<field input="counter" parser="UInt"/>"#;
        for value in [
            "0",
            "42",
            "9223372036854775808",
            "18446744073709551615",
            r#""18446744073709551615""#,
        ] {
            let record =
                parse_integer_mapping(&format!(r#"{{"counter":{value}}}"#), fields).unwrap();
            let expected = value.trim_matches('"').parse::<u64>().unwrap();
            assert_eq!(record.get("counter"), Some(&Value::UInt(expected)));
        }
        for value in [
            "-1",
            "1.5",
            "1e3",
            "true",
            "[]",
            r#"{"nested":1}"#,
            "18446744073709551616",
        ] {
            assert!(
                parse_integer_mapping(&format!(r#"{{"counter":{value}}}"#), fields).is_err(),
                "accepted {value}"
            );
        }
        let record = parse_integer_mapping(r#"{"counter":null}"#, fields).unwrap();
        assert_eq!(record.get("counter"), Some(&Value::Null()));
    }

    #[test]
    fn uint_json_array_mapping_checks_each_element() {
        let fields = r#"<array><field input="counters" parser="UInt"/></array>"#;
        let record = parse_integer_mapping(
            r#"{"counters":[0,"18446744073709551615",9223372036854775808,null]}"#,
            fields,
        )
        .unwrap();
        assert_eq!(
            record.get("counters"),
            Some(&Value::Array(vec![
                Value::UInt(0),
                Value::UInt(u64::MAX),
                Value::UInt(9_223_372_036_854_775_808),
                Value::Null()
            ]))
        );
        for input in [
            r#"{"counters":[-1]}"#,
            r#"{"counters":["-1"]}"#,
            r#"{"counters":[1.5]}"#,
            r#"{"counters":[true]}"#,
            r#"{"counters":[{"nested":1}]}"#,
        ] {
            let error = parse_integer_mapping(input, fields).unwrap_err();
            assert!(error.to_string().contains("counters"), "{error}");
        }
    }

    #[test]
    fn uint_and_int_json_mappings_validate_all_aliases() {
        let fields = r#"<field input="value" output="unsigned" parser="UInt"/><field input="value" output="signed" parser="Int"/>"#;
        let record = parse_integer_mapping(r#"{"value":42}"#, fields).unwrap();
        assert_eq!(record.get("unsigned"), Some(&Value::UInt(42)));
        assert_eq!(record.get("signed"), Some(&Value::Int(42)));
        assert!(parse_integer_mapping(r#"{"value":18446744073709551615}"#, fields).is_err());
        let arrays = r#"<array><field input="values" output="unsigned" parser="UInt"/></array><array><field input="values" output="signed" parser="Int"/></array>"#;
        let record = parse_integer_mapping(r#"{"values":[42]}"#, arrays).unwrap();
        assert_eq!(
            record.get("unsigned"),
            Some(&Value::Array(vec![Value::UInt(42)]))
        );
        assert_eq!(
            record.get("signed"),
            Some(&Value::Array(vec![Value::Int(42)]))
        );
        assert!(parse_integer_mapping(r#"{"values":[18446744073709551615]}"#, arrays).is_err());
    }

    #[test]
    fn json_array_aliases_keep_their_individual_string_parsers() {
        let fields = r#"<array><field input="values" output="upper" parser="StringToUpper"/></array><array><field input="values" output="lower" parser="StringToLower"/></array>"#;
        let record = parse_integer_mapping(r#"{"values":["AbC"]}"#, fields).unwrap();
        assert_eq!(
            record.get("upper"),
            Some(&Value::Array(vec![Value::String("ABC".into())]))
        );
        assert_eq!(
            record.get("lower"),
            Some(&Value::Array(vec![Value::String("abc".into())]))
        );
    }

    #[test]
    fn uint_dynamic_json_mappings_use_the_declared_fallback() {
        let fields = r#"<field input="value" parser="Dynamic"><parser value="UInt"/><parser value="String"/></field>"#;
        let record = parse_integer_mapping(r#"{"value":-1}"#, fields).unwrap();
        assert_eq!(record.get("value"), Some(&Value::String("-1".into())));
        let record = parse_integer_mapping(r#"{"value":18446744073709551615}"#, fields).unwrap();
        assert_eq!(record.get("value"), Some(&Value::UInt(u64::MAX)));
        let signed = r#"<field input="value" parser="Int"/>"#;
        assert!(parse_integer_mapping(r#"{"value":18446744073709551615}"#, signed).is_err());
    }

    #[test]
    fn json_numeric_dates_use_the_configured_codec_without_changing_other_fields() {
        let fields = concat!(
            r#"<field input="stamp" output="date" parser="DateTime" date_codec="timestamp_ms"/>"#,
            r#"<field input="stamp" output="number" parser="String"/>"#,
            r#"<array><field input="times" parser="DateTime" date_codec="timestamp_ns"/></array>"#,
        );
        let record = parse_integer_mapping(
            r#"{"stamp":1700000000123,"times":[1700000000123456789,null]}"#,
            fields,
        )
        .unwrap();
        let date = chrono::DateTime::from_timestamp(1_700_000_000, 123_000_000).unwrap();
        let precise = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        assert_eq!(record.get("date"), Some(&Value::Date(date)));
        assert_eq!(record.get("number"), Some(&Value::Int(1_700_000_000_123)));
        assert_eq!(
            record.get("times"),
            Some(&Value::Array(vec![Value::Date(precise), Value::Null()]))
        );
    }

    #[test]
    fn uint_alias_keeps_other_native_scalar_mappings_unchanged() {
        let fields = r#"<field input="value" output="unsigned" parser="UInt"/><field input="value" output="text" parser="String"/><field input="value" output="date" parser="DateTime"/>"#;
        let record = parse_integer_mapping(r#"{"value":42}"#, fields).unwrap();
        assert_eq!(record.get("unsigned"), Some(&Value::UInt(42)));
        assert_eq!(record.get("text"), Some(&Value::Int(42)));
        assert_eq!(record.get("date"), Some(&Value::Int(42)));
    }

    #[test]
    fn uint_array_mapping_rejects_non_array_containers() {
        let fields = r#"<array><field input="values" parser="UInt"/></array>"#;
        for value in [r#"{}"#, r#"{"counter":-1}"#, "42", "true", r#""42""#] {
            let error =
                parse_integer_mapping(&format!(r#"{{"values":{value}}}"#), fields).unwrap_err();
            assert!(error.to_string().contains("values"), "{error}");
        }
        assert_eq!(
            parse_integer_mapping(r#"{"values":null}"#, fields)
                .unwrap()
                .get("values"),
            Some(&Value::Null())
        );
        assert_eq!(
            parse_integer_mapping(r#"{"values":[]}"#, fields)
                .unwrap()
                .get("values"),
            Some(&Value::Array(vec![]))
        );
    }

    #[test]
    fn uint_multi_input_null_uses_the_checked_default() {
        let fields = r#"<multi_input output="joined" parser="Join" separator=":"><field input="label" parser="String"/><field input="counter" parser="UInt" default_value="7"/></multi_input>"#;
        let record = parse_integer_mapping(r#"{"label":"count","counter":null}"#, fields).unwrap();
        assert_eq!(record.get("joined"), Some(&Value::String("count:7".into())));
    }

    #[test]
    fn uint_jsonl_reports_bad_records_and_continues() {
        let folder = test_folder("uint_jsonl_checked");
        let input = folder.join("input.jsonl");
        fs::write(
            &input,
            concat!(
                "{\"counter\":18446744073709551615}\n",
                "{\"counter\":-1}\n",
                "{\"counter\":0}\n",
            ),
        )
        .unwrap();
        let configuration = PluginConfiguration::from_str(
            r#"<plugin parser="Jsonl"><mapping data_type="counter"><fields><field input="counter" parser="UInt"/></fields></mapping></plugin>"#,
            None, None,
        ).unwrap();
        let report = parse_jsonl(
            input.to_str().unwrap(),
            RunConfiguration::new(vec![output_conf("checked", &folder)], true, None),
            configuration,
            Metadata::new("test".into()),
        );
        assert_eq!(report.num_errors, 1);
        let error = report.last_error.as_deref().unwrap();
        assert!(
            error.contains("Line 2:") && error.contains("counter"),
            "{error}"
        );
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 2);
        let output = fs::read_to_string(folder.join("checked.counter.jsonl")).unwrap();
        let rows: Vec<JsonValue> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["counter"].as_u64(), Some(u64::MAX));
        assert_eq!(rows[1]["counter"].as_u64(), Some(0));
        remove_dir_if_exists(&folder);
    }

    #[test]
    fn uint_native_json_mapping_supports_multi_input_fields() {
        let fields = r#"<multi_input output="joined" parser="Join" separator=":"><field input="label" parser="String"/><field input="counter" parser="UInt"/></multi_input>"#;
        let record = parse_integer_mapping(
            r#"{"label":"count","counter":18446744073709551615}"#,
            fields,
        )
        .unwrap();
        assert_eq!(
            record.get("joined"),
            Some(&Value::String("count:18446744073709551615".into()))
        );
        assert!(parse_integer_mapping(r#"{"label":"count","counter":-1}"#, fields).is_err());
    }

    #[test]
    fn json_native_integers_preserve_signed_boundaries_and_precision() {
        let json = serde_json::from_str::<JsonValue>(
            r#"{"numbers":[-9223372036854775808,9223372036854775807,9007199254740991,9007199254740992,9007199254740993]}"#,
        )
        .unwrap();
        let mut record = Record::new();
        parse_json_object(
            json.as_object().unwrap().clone(),
            None,
            true,
            &mut record,
            &mut MultiInputContext::new(0),
        )
        .unwrap();

        assert_eq!(
            record.get("numbers"),
            Some(&Value::Array(vec![
                Value::Int(i64::MIN),
                Value::Int(i64::MAX),
                Value::Int(9_007_199_254_740_991),
                Value::Int(9_007_199_254_740_992),
                Value::Int(9_007_199_254_740_993),
            ]))
        );
        let mut output = String::new();
        record
            .json_serialise(&mut output, &crate::DateOutputCodec::Iso(), true)
            .unwrap();
        assert_eq!(serde_json::from_str::<JsonValue>(&output).unwrap(), json);
    }

    #[test]
    fn json_native_unsigned_integers_roundtrip_in_all_containers() {
        for number in ["9223372036854775808", "18446744073709551615"] {
            for input in [
                format!(r#"{{"number":{number}}}"#),
                format!(r#"{{"nested":{{"number":{number}}}}}"#),
                format!(r#"{{"numbers":[1,{number}]}}"#),
                format!(r#"{{"items":[{{"number":{number}}}]}}"#),
            ] {
                let json: JsonValue = serde_json::from_str(&input).unwrap();
                let mut record = Record::new();
                parse_json_object(
                    json.as_object().unwrap().clone(),
                    None,
                    true,
                    &mut record,
                    &mut MultiInputContext::new(0),
                )
                .unwrap();
                let mut output = String::new();
                record
                    .json_serialise(&mut output, &crate::DateOutputCodec::Iso(), true)
                    .unwrap();
                assert_eq!(serde_json::from_str::<JsonValue>(&output).unwrap(), json);
            }
        }
    }

    #[test]
    fn jsonl_unsigned_integers_keep_every_record_and_exact_value() {
        let output_folder = test_folder("jsonl_unsigned_integers");
        let input_path = output_folder.join("input.jsonl");
        let input = concat!(
            "{\"event\":\"first\",\"number\":9223372036854775807}\n",
            "{\"event\":\"unsigned\",\"number\":9223372036854775808}\n",
            "{\"event\":\"maximum\",\"number\":18446744073709551615}\n",
            "{\"event\":\"last\",\"number\":9007199254740993}\n",
        );
        fs::write(&input_path, input).unwrap();
        let report = parse_jsonl(
            input_path.to_str().unwrap(),
            RunConfiguration::new(vec![output_conf("unsigned", &output_folder)], true, None),
            json_plugin_config("json_edge", simple_event_mapping()),
            Metadata::new("test".into()),
        );
        assert_eq!(report.num_errors, 0, "{:?}", report.last_error);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 4);
        let output = fs::read_to_string(output_folder.join("unsigned.json_edge.jsonl")).unwrap();
        let records: Vec<JsonValue> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records[0]["number"].as_i64(), Some(i64::MAX));
        assert_eq!(
            records[1]["number"].as_u64(),
            Some(9_223_372_036_854_775_808)
        );
        assert_eq!(records[2]["number"].as_u64(), Some(u64::MAX));
        assert_eq!(records[3]["number"].as_i64(), Some(9_007_199_254_740_993));
        remove_dir_if_exists(&output_folder);
    }

    fn nested_json_mapping() -> FieldMapping {
        FieldMapping::new(
            vec![
                Field::Single {
                    name: FieldName::new("event".to_owned(), false, None, None, None),
                    parser: Parser::String(),
                    default_value: None,
                },
                Field::Object {
                    name: FieldName::new("details".to_owned(), false, None, None, None),
                    ignore: false,
                    fields: vec![
                        Field::Single {
                            name: FieldName::new("user".to_owned(), false, None, None, None),
                            parser: Parser::String(),
                            default_value: None,
                        },
                        Field::Single {
                            name: FieldName::new("success".to_owned(), false, None, None, None),
                            parser: Parser::Bool(),
                            default_value: None,
                        },
                    ],
                },
                Field::Array(ArrayField::new(Field::Object {
                    name: FieldName::new("items".to_owned(), false, None, None, None),
                    ignore: false,
                    fields: vec![
                        Field::Single {
                            name: FieldName::new("name".to_owned(), false, None, None, None),
                            parser: Parser::String(),
                            default_value: None,
                        },
                        Field::Single {
                            name: FieldName::new("size".to_owned(), false, None, None, None),
                            parser: Parser::Int(),
                            default_value: None,
                        },
                    ],
                })),
            ],
            None,
        )
    }

    fn multi_input_mapping() -> FieldMapping {
        FieldMapping::new(
            vec![Field::Multi(MultiInputField::new(
                vec![
                    Field::Single {
                        name: FieldName::new("left".to_owned(), false, None, None, None),
                        parser: Parser::String(),
                        default_value: None,
                    },
                    Field::Single {
                        name: FieldName::new("right".to_owned(), false, None, None, None),
                        parser: Parser::String(),
                        default_value: None,
                    },
                ],
                FieldName::new(
                    "joined".to_owned(),
                    false,
                    Some("joined".to_owned()),
                    None,
                    None,
                ),
                MultiParser::Join("-".to_owned(), false),
            ))],
            None,
        )
    }

    #[test]
    fn jsonl_empty_plugin_configuration_returns_typed_error_without_opening_input() {
        let output_folder = test_folder("jsonl_empty_plugin_configuration");
        let run_config = RunConfiguration::new(
            vec![output_conf("empty_plugin", &output_folder)],
            true,
            None,
        );

        let report = parse_jsonl(
            "does-not-exist.jsonl",
            run_config,
            PluginConfiguration::default(),
            Metadata::new("test".into()),
        );

        assert_eq!(report.num_errors, 1);
        assert!(
            report
                .last_error
                .as_deref()
                .unwrap()
                .contains("Could not retrieve DataTypeMapping")
        );
        assert!(report.output_reports.is_empty());
        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn jsonl_empty_output_configuration_is_rejected_before_opening_input() {
        let report = parse_jsonl(
            "does-not-exist.jsonl",
            RunConfiguration::new(vec![], true, None),
            json_plugin_config("json", simple_event_mapping()),
            Metadata::new("test".into()),
        );

        assert_eq!(report.num_errors, 1);
        assert!(
            report
                .last_error
                .as_deref()
                .unwrap()
                .contains("at least one output")
        );
        assert!(report.output_reports.is_empty());
    }

    #[test]
    fn jsonl_multi_input_partials_do_not_leak_between_records() {
        let output_folder = test_folder("jsonl_multi_input_record_scoped");
        let input_path = output_folder.join("input.jsonl");
        fs::write(
            &input_path,
            "{\"left\":\"stale-left\"}\n{\"right\":\"fresh-right\"}\n{\"left\":\"good-left\",\"right\":\"good-right\"}\n",
        )
        .unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("multi", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_multi", multi_input_mapping());

        let report = parse_jsonl(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("host-json".into()),
        );

        assert_eq!(report.num_errors, 0);
        let output_path = output_folder.join("multi.json_multi.jsonl");
        let output = fs::read_to_string(output_path).unwrap();
        let records: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(records.len(), 3);
        assert!(records[0]["joined"].is_null());
        assert!(records[1]["joined"].is_null());
        assert_eq!(records[2]["joined"], "good-left-good-right");
    }

    #[test]
    fn jsonl_malformed_line_records_error_and_continues() {
        let output_folder = test_folder("jsonl_malformed_line");
        let input_path = output_folder.join("input.jsonl");
        fs::write(
            &input_path,
            "{\"event\":\"first\"}\n{not valid json}\n{\"event\":\"second\"}\n",
        )
        .unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("malformed", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", simple_event_mapping());

        let report = parse_jsonl(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.num_errors, 1);
        assert!(report.last_error.is_some());
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 2);

        let jsonl = fs::read_to_string(output_folder.join("malformed.json_edge.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "first");
        assert_eq!(lines[1]["event"], "second");

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn jsonl_empty_input_produces_empty_output_report() {
        let output_folder = test_folder("jsonl_empty_input");
        let input_path = output_folder.join("empty.jsonl");
        fs::write(&input_path, "").unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("empty", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", simple_event_mapping());

        let report = parse_jsonl(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.last_error, None);
        assert_eq!(report.num_errors, 0);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 0);
        let jsonl = fs::read_to_string(output_folder.join("empty.json_edge.jsonl")).unwrap();
        assert!(jsonl.is_empty());

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json_nested_objects_and_arrays_follow_mapping() {
        let output_folder = test_folder("json_nested_objects_arrays");
        let input_path = output_folder.join("nested.json");
        fs::write(
            &input_path,
            r#"{
                "event": "login",
                "details": { "user": "alice", "success": true },
                "items": [
                    { "name": "one", "size": 1 },
                    { "name": "two", "size": 2 }
                ]
            }"#,
        )
        .unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("nested", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", nested_json_mapping());

        let report = parse_json(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.last_error, None);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);
        let jsonl = fs::read_to_string(output_folder.join("nested.json_edge.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(line["event"], "login");
        assert_eq!(line["details"]["user"], "alice");
        assert_eq!(line["details"]["success"], true);
        assert_eq!(line["items"][0]["name"], "one");
        assert_eq!(line["items"][1]["size"], 2);

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json_top_level_non_object_reports_error_and_writes_no_records() {
        let output_folder = test_folder("json_top_level_non_object");
        let input_path = output_folder.join("array.json");
        fs::write(&input_path, r#"[{"event":"ignored"}]"#).unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("array", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", simple_event_mapping());

        let report = parse_json(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.num_errors, 1);
        assert!(
            report.last_error.as_deref().is_some_and(
                |error| error.contains("JSON value") && error.contains("not an object")
            )
        );
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 0);
        let jsonl = fs::read_to_string(output_folder.join("array.json_edge.jsonl")).unwrap();
        assert!(jsonl.is_empty());

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn jsonl_non_object_reports_line_error_and_continues() {
        let output_folder = test_folder("jsonl_non_object");
        let input_path = output_folder.join("input.jsonl");
        fs::write(
            &input_path,
            "{\"event\":\"first\"}\n[1, 2, 3]\n{\"event\":\"second\"}\n",
        )
        .unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("objects", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", simple_event_mapping());

        let report = parse_jsonl(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.num_errors, 1);
        assert!(
            report
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("Line 2") && error.contains("not an object"))
        );
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 2);

        let jsonl = fs::read_to_string(output_folder.join("objects.json_edge.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "first");
        assert_eq!(lines[1]["event"], "second");

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn jsonl_container_type_mismatches_report_errors_and_continue() {
        let output_folder = test_folder("jsonl_container_type_mismatches");
        let input_path = output_folder.join("input.jsonl");
        fs::write(
            &input_path,
            concat!(
                "{\"event\":\"bad object\",\"details\":\"alice\",\"items\":[]}\n",
                "{\"event\":\"bad array\",\"details\":{},\"items\":{}}\n",
                "{\"event\":\"valid\",\"details\":{},\"items\":[]}\n"
            ),
        )
        .unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("containers", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", nested_json_mapping());

        let report = parse_jsonl(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.num_errors, 2);
        assert!(
            report
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("Line 2") && error.contains("Array"))
        );
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);

        let jsonl = fs::read_to_string(output_folder.join("containers.json_edge.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(line["event"], "valid");

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json_default_ignore_suppresses_unknown_nested_objects() {
        let output_folder = test_folder("json_default_ignore_nested");
        let input_path = output_folder.join("nested_unknown.json");
        fs::write(
            &input_path,
            r#"{
                "details": { "secret": "hidden" }
            }"#,
        )
        .unwrap();
        let run_config =
            RunConfiguration::new(vec![output_conf("ignored", &output_folder)], true, None);
        let plugin_config = json_plugin_config(
            "json_edge",
            FieldMapping::new(vec![], Some(Parser::Ignore())),
        );

        let report = parse_json(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.last_error, None);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);
        let jsonl = fs::read_to_string(output_folder.join("ignored.json_edge.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert!(line.get("details").is_none());
        assert_eq!(line["ogre_md"]["computer"], "test");

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json_default_ignore_only_emits_mapped_primitives() {
        let output_folder = test_folder("json_default_ignore_primitives");
        let input_path = output_folder.join("unknown_primitives.json");
        fs::write(
            &input_path,
            r#"{
                "known": "visible",
                "unknown_string": "hidden",
                "unknown_int": 7,
                "unknown_bool": true,
                "unknown_null": null,
                "unknown_array": ["hidden", 1, false]
            }"#,
        )
        .unwrap();
        let field_mapping = FieldMapping::new(
            vec![Field::Single {
                name: FieldName::new("known".to_owned(), false, None, None, None),
                parser: Parser::String(),
                default_value: None,
            }],
            Some(Parser::Ignore()),
        );
        let run_config =
            RunConfiguration::new(vec![output_conf("ignored", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", field_mapping);

        let report = parse_json(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.last_error, None);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);
        let jsonl = fs::read_to_string(output_folder.join("ignored.json_edge.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(line["known"], "visible");
        assert!(line.get("unknown_string").is_none());
        assert!(line.get("unknown_int").is_none());
        assert!(line.get("unknown_bool").is_none());
        assert!(line.get("unknown_null").is_none());
        assert!(line.get("unknown_array").is_none());
        assert_eq!(line["ogre_md"]["computer"], "test");

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json_string_primitives_apply_configured_parsers_without_coercing_native_values() {
        let output_folder = test_folder("json_string_primitives_configured_parsers");
        let input_path = output_folder.join("input.json");
        fs::write(
            &input_path,
            r#"{
                "string_int": "42",
                "string_bool": "false",
                "native_int": 7,
                "native_bool": true
            }"#,
        )
        .unwrap();

        let field_mapping = FieldMapping::new(
            vec![
                Field::Single {
                    name: FieldName::new(
                        "string_int".to_owned(),
                        false,
                        Some("parsed_int".to_owned()),
                        None,
                        None,
                    ),
                    parser: Parser::Int(),
                    default_value: None,
                },
                Field::Single {
                    name: FieldName::new(
                        "string_bool".to_owned(),
                        false,
                        Some("parsed_bool".to_owned()),
                        None,
                        None,
                    ),
                    parser: Parser::Bool(),
                    default_value: None,
                },
                Field::Single {
                    name: FieldName::new("native_int".to_owned(), false, None, None, None),
                    parser: Parser::String(),
                    default_value: None,
                },
                Field::Single {
                    name: FieldName::new("native_bool".to_owned(), false, None, None, None),
                    parser: Parser::String(),
                    default_value: None,
                },
            ],
            None,
        );
        let run_config =
            RunConfiguration::new(vec![output_conf("primitive", &output_folder)], true, None);
        let plugin_config = json_plugin_config("json_edge", field_mapping);

        let report = parse_json(
            input_path.to_str().unwrap(),
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.last_error, None);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);
        let jsonl = fs::read_to_string(output_folder.join("primitive.json_edge.jsonl")).unwrap();
        let line: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(line["parsed_int"], 42);
        assert_eq!(line["parsed_bool"], false);
        assert_eq!(line["native_int"], 7);
        assert_eq!(line["native_bool"], true);

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json_date_string_mapping_emits_timeline_record() {
        let output_folder = test_folder("json_date_string_timeline");
        let output_conf = OutputConfiguration::new(
            "json_timeline".to_string(),
            output_folder.display().to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            true,
            true,
            HashMap::new(),
        );
        let run_config = RunConfiguration::new(vec![output_conf], true, None);
        let xml = fs::read_to_string("test_data/json/json.xml").unwrap();
        let plugin_config = PluginConfiguration::from_str(&xml, None, None).unwrap();

        let report = parse_json(
            "test_data/json/json_file.json",
            run_config,
            plugin_config,
            Metadata::new("test".into()),
        );

        assert_eq!(report.last_error, None);
        assert_eq!(report.output_reports[0].file_reports[0].num_lines, 1);
        let jsonl =
            fs::read_to_string(output_folder.join("json_timeline.json_test.jsonl")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        let line = lines[0].as_object().unwrap();
        assert_eq!(
            line.get("timestamp").unwrap().as_str().unwrap(),
            "2016-04-26T21:30:13.520562+00:00"
        );
        assert_eq!(
            line.get("timestamp_meaning").unwrap().as_str().unwrap(),
            "System Time"
        );
        assert_eq!(
            line.get("data").unwrap()["system"]["time_created"]["system_time"],
            "2016-04-26T21:30:13.520562+00:00"
        );

        remove_dir_if_exists(&output_folder);
    }

    #[test]
    fn json() {
        let output_folder = ".tmp";
        let base_file_name = "json";
        let targetfile = format!("{output_folder}/{base_file_name}.json_test.jsonl");
        if Path::new(&targetfile).exists() {
            fs::remove_file(&targetfile).unwrap();
        }

        let output_conf = OutputConfiguration::new(
            base_file_name.to_string(),
            output_folder.to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            false,
            true,
            HashMap::new(),
        );

        let configuration = RunConfiguration::new(vec![output_conf], true, None);
        let xml = fs::read_to_string("test_data/json/json.xml").unwrap();
        let plugin_config = PluginConfiguration::from_str(&xml, None, None).unwrap();

        let metadata = Metadata::new("test".into());

        let report = parse_json(
            "test_data/json/json_file.json",
            configuration,
            plugin_config,
            metadata,
        );

        if let Some(e) = report.last_error {
            panic!("{e}");
        }

        let jsonl = fs::read_to_string(targetfile).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(1, lines.len());

        let line = lines[0].as_object().unwrap();
        let int_array = line.get("int_array").unwrap().as_array().unwrap();
        assert_eq!(int_array[1].as_i64().unwrap(), 8);

        let unmaped = line.get("unmapped").unwrap().as_array().unwrap();
        assert!(
            unmaped[1]
                .as_object()
                .unwrap()
                .get("device_updated")
                .unwrap()
                .as_bool()
                .unwrap()
        );
    }

    #[test]
    fn jsonl() {
        let output_folder = ".tmp";
        let base_file_name = "json";
        let targetfile = format!("{output_folder}/{base_file_name}.web_history.jsonl");
        if Path::new(&targetfile).exists() {
            fs::remove_file(&targetfile).unwrap();
        }

        let output_conf = OutputConfiguration::new(
            base_file_name.to_string(),
            output_folder.to_string(),
            "file".to_string(),
            "jsonl".to_string(),
            "iso".to_string(),
            false,
            true,
            HashMap::new(),
        );

        let configuration = RunConfiguration::new(vec![output_conf], true, None);
        let xml = fs::read_to_string("test_data/json/web_history_jsonl.xml").unwrap();
        let plugin_config = PluginConfiguration::from_str(&xml, None, None).unwrap();

        let metadata = Metadata::new("test".into());

        let report = parse_jsonl(
            "test_data/json/web_history.jsonl",
            configuration,
            plugin_config,
            metadata,
        );

        if let Some(e) = report.last_error {
            panic!("{e}");
        }

        let jsonl = fs::read_to_string(targetfile).unwrap();
        let lines: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(3, lines.len());
    }
}
