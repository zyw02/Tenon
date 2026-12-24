//! Only JSON and method/future references have an AIOS S3 mapping. A peer
//! must not silently turn a live object, binary buffer or BigInt into text.
use super::*;
pub fn data(value: Value) -> Value {
    json!({"type":"data","value":value})
}
pub fn undefined() -> Value {
    json!({"type":"undefined"})
}
pub fn decode(v: &Value) -> Result<Value> {
    match v["type"].as_str() {
        Some("data") => Ok(v.get("value").ok_or("missing JSON value")?.clone()),
        Some("undefined") => Ok(Value::Null),
        Some("record") => {
            let obj = v["value"].as_object().ok_or("invalid record")?;
            let mut map = serde_json::Map::new();
            for (k, value) in obj {
                map.insert(k.clone(), decode(value)?);
            }
            Ok(Value::Object(map))
        }
        Some("list") => v["value"]
            .as_array()
            .ok_or("invalid list")?
            .iter()
            .map(decode)
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        _ => Err("unsupported non-JSON wire value".into()),
    }
}
pub fn reference(v: &Value, kind: &str) -> Result<u64> {
    let x = &v["value"];
    if v["type"] != "reference" || x["kind"] != kind || x["home"] != false {
        return Err("invalid peer reference".into());
    }
    x["id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| "missing peer reference id".into())
}
pub fn grant(n: u64) -> Value {
    json!({"type":"reference","value":{"id":n,"kind":"function","home":false,"origin":[]}})
}
pub fn argument(payload: Value, arity: u8) -> Result<Value> {
    match arity {
        0 if payload.is_null() => Ok(json!([])),
        1 => Ok(Value::Array(vec![payload])),
        n if n > 1
            && payload
                .as_array()
                .is_some_and(|a| a.len() == usize::from(n)) =>
        {
            Ok(payload)
        }
        _ => Err("bad number of arguments".into()),
    }
}
pub fn payload(args: Value, arity: u8) -> Result<Value> {
    if !args
        .as_array()
        .is_some_and(|a| a.len() == usize::from(arity))
    {
        return Err("wrong method arity".into());
    }
    Ok(match arity {
        0 => Value::Null,
        1 => args[0].clone(),
        _ => args,
    })
}
pub fn text(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)
        .ok_or_else(|| "expected nonempty name".into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_argument_that_is_an_array_is_distinct_from_multiple_arguments() -> Result<()> {
        let arg = json!([false, null]);
        assert_eq!(argument(arg.clone(), 1)?, json!([[false, null]]));
        assert_eq!(argument(arg.clone(), 2)?, arg);
        for n in [1, 2] {
            assert_eq!(payload(argument(arg.clone(), n)?, n)?, arg);
        }
        assert!(argument(arg, 0).is_err());
        assert!(decode(&grant(1)).is_err());
        assert!(reference(&grant(1), "future").is_err());
        Ok(())
    }
}
