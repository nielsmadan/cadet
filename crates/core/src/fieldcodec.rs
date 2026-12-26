use crate::config::FieldType;
use crate::model::FieldValue;

pub fn encode_field(v: &FieldValue) -> (&'static str, String) {
    match v {
        FieldValue::Str(s) => ("str", s.clone()),
        FieldValue::Int(i) => ("int", i.to_string()),
        FieldValue::Float(f) => ("float", f.to_string()),
        FieldValue::Bool(b) => ("bool", b.to_string()),
        FieldValue::Date(d) => ("date", d.clone()),
        // Prefix non-empty lists with \u{1f} so "" encodes [] while "\u{1f}" encodes [""].
        FieldValue::List(items) => {
            if items.is_empty() {
                ("list", String::new())
            } else {
                ("list", format!("\u{1f}{}", items.join("\u{1f}")))
            }
        }
    }
}

pub fn decode_field(kind: &str, raw: &str) -> FieldValue {
    match kind {
        "int" => raw
            .parse()
            .map(FieldValue::Int)
            .unwrap_or_else(|_| FieldValue::Str(raw.into())),
        "float" => parse_finite_float(raw),
        "bool" => parse_bool(raw),
        "date" => FieldValue::Date(raw.into()),
        "list" => {
            if raw.is_empty() {
                FieldValue::List(vec![])
            } else {
                let rest = raw.strip_prefix('\u{1f}').unwrap_or(raw);
                FieldValue::List(rest.split('\u{1f}').map(str::to_string).collect())
            }
        }
        _ => FieldValue::Str(raw.into()),
    }
}

pub fn coerce_scalar_field(ty: &FieldType, raw: &str) -> FieldValue {
    match ty {
        FieldType::Int => raw
            .parse()
            .map(FieldValue::Int)
            .unwrap_or_else(|_| FieldValue::Str(raw.into())),
        FieldType::Float => parse_finite_float(raw),
        FieldType::Bool => parse_bool(raw),
        FieldType::Date | FieldType::DateTime => FieldValue::Date(raw.into()),
        FieldType::Str | FieldType::Text | FieldType::Enum(_) | FieldType::ListStr => {
            FieldValue::Str(raw.into())
        }
    }
}

pub fn coerce_stored_field(ty: &FieldType, raw: &str) -> FieldValue {
    match ty {
        FieldType::ListStr => decode_field("list", raw),
        _ => coerce_scalar_field(ty, raw),
    }
}

fn parse_bool(raw: &str) -> FieldValue {
    match raw {
        "true" | "True" | "TRUE" => FieldValue::Bool(true),
        "false" | "False" | "FALSE" => FieldValue::Bool(false),
        _ => FieldValue::Str(raw.into()),
    }
}

fn parse_finite_float(raw: &str) -> FieldValue {
    raw.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
        .map(FieldValue::Float)
        .unwrap_or_else(|| FieldValue::Str(raw.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_round_trips_empty_and_single_empty_string() {
        let (k_empty, v_empty) = encode_field(&FieldValue::List(vec![]));
        assert_eq!(decode_field(k_empty, &v_empty), FieldValue::List(vec![]));

        let (k_one, v_one) = encode_field(&FieldValue::List(vec!["".into()]));
        assert_eq!(
            decode_field(k_one, &v_one),
            FieldValue::List(vec!["".into()])
        );

        let mixed = vec!["a".into(), "".into(), "b".into()];
        let (k_mix, v_mix) = encode_field(&FieldValue::List(mixed.clone()));
        assert_eq!(decode_field(k_mix, &v_mix), FieldValue::List(mixed));
    }

    #[test]
    fn float_accepts_finite_and_falls_back_on_non_finite() {
        let (kind, encoded) = encode_field(&FieldValue::Float(3.5));
        assert_eq!(decode_field(kind, &encoded), FieldValue::Float(3.5));
        assert_eq!(
            coerce_stored_field(&FieldType::Float, "-2.25"),
            FieldValue::Float(-2.25)
        );

        for raw in ["NaN", "inf", "-inf", "Infinity", "-Infinity", "abc"] {
            assert_eq!(decode_field("float", raw), FieldValue::Str(raw.into()));
            assert_eq!(
                coerce_stored_field(&FieldType::Float, raw),
                FieldValue::Str(raw.into())
            );
        }
    }

    #[test]
    fn coerces_stored_values_across_types() {
        assert_eq!(
            coerce_stored_field(&FieldType::Int, "42"),
            FieldValue::Int(42)
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Int, "nope"),
            FieldValue::Str("nope".into())
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Bool, "true"),
            FieldValue::Bool(true)
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Bool, "false"),
            FieldValue::Bool(false)
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Date, "2026-12-22"),
            FieldValue::Date("2026-12-22".into())
        );
        assert_eq!(
            coerce_stored_field(&FieldType::DateTime, "2026-12-22T12:00:00Z"),
            FieldValue::Date("2026-12-22T12:00:00Z".into())
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Str, "123"),
            FieldValue::Str("123".into())
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Text, "line1\nline2"),
            FieldValue::Str("line1\nline2".into())
        );
        assert_eq!(
            coerce_stored_field(&FieldType::Enum(vec!["a".into()]), "a"),
            FieldValue::Str("a".into())
        );
        assert_eq!(
            coerce_stored_field(&FieldType::ListStr, "\u{1f}x\u{1f}"),
            FieldValue::List(vec!["x".into(), "".into()])
        );
        assert_eq!(
            coerce_stored_field(&FieldType::ListStr, ""),
            FieldValue::List(vec![])
        );
    }

    #[test]
    fn bool_accepts_yaml_case_variants_and_keeps_unknown_as_string() {
        for raw in ["true", "True", "TRUE"] {
            assert_eq!(
                coerce_stored_field(&FieldType::Bool, raw),
                FieldValue::Bool(true),
                "{raw}"
            );
            assert_eq!(decode_field("bool", raw), FieldValue::Bool(true), "{raw}");
        }
        for raw in ["false", "False", "FALSE"] {
            assert_eq!(
                coerce_stored_field(&FieldType::Bool, raw),
                FieldValue::Bool(false),
                "{raw}"
            );
            assert_eq!(decode_field("bool", raw), FieldValue::Bool(false), "{raw}");
        }
        for raw in ["maybe", "yes", "no", "1", "0", "tRuE", ""] {
            assert_eq!(
                coerce_stored_field(&FieldType::Bool, raw),
                FieldValue::Str(raw.into()),
                "{raw}"
            );
            assert_eq!(
                decode_field("bool", raw),
                FieldValue::Str(raw.into()),
                "{raw}"
            );
        }
    }
}
