use opi_ai::schema;
use serde_json::{Value, json};

fn main() {
    let validator = schema::compile(json!({"type": "integer"})).unwrap();
    // rejects E0308
    let _ = validator.check(&1_u128);
    // rejects E0308
    let _ = validator.check(&[0_u8, 255]);
    // rejects E0308
    let _ = validator.check(&None::<Value>);
    // rejects E0308
    let _: u64 = validator.coerce(&json!("42")).unwrap();
    // rejects E0107
    let _ = schema::compile::<u64>(json!({}));
}
