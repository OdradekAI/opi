use opi_ai::streaming_json::StreamingJsonParser;
use serde_json::{Value, json};

fn main() {
    let path = std::env::args_os().nth(1).expect("JSON fixture");
    let cases: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let rows: Vec<_> = cases
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let mut parsers: Vec<_> = (0..case["streams"].as_u64().unwrap())
                .map(|_| StreamingJsonParser::new())
                .collect();
            let fragments: Vec<_> = case["fragments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|step| {
                    let index = step[0].as_u64().unwrap() as usize;
                    let parser = &mut parsers[index];
                    let changes = parser.append(step[1].as_str().unwrap());
                    let snapshot = parser.snapshot();
                    json!([index, changes, snapshot.is_some(), snapshot])
                })
                .collect();
            json!({"id": case["id"], "fragments": fragments})
        })
        .collect();
    println!("{}", json!(rows));
}
