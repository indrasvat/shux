//! `attention.list`, `attention.dismiss`, `attention.restore`.

use serde_json::{Value, json};
use shux_rpc::{Policy, Sensitivity};

use crate::attention::Attention;
use crate::rpc::params::required_str;

pub(crate) fn register_attention_methods(
    builder: shux_rpc::RouterBuilder,
    attention: Attention,
    bus: shux_core::bus::EventBus,
) -> shux_rpc::RouterBuilder {
    let (a1, a2, a3) = (attention.clone(), attention.clone(), attention);
    builder
        .register_with_policy(
            "attention.list",
            Policy::fixed(Sensitivity::ContentRead),
            move |_params: Option<Value>| {
                let (attention, bus) = (a1.clone(), bus.clone());
                async move {
                    // Read before the rows: an event after it is replayed by
                    // a watch resumed from `seq`.
                    let seq = bus.current_seq();
                    let (rows, counts) = attention.snapshot();
                    Ok(json!({
                        "instance": crate::registry::instance(),
                        "label": crate::registry::own_label(),
                        "seq": seq,
                        "rows": rows,
                        "counts": counts,
                    }))
                }
            },
        )
        .register_with_policy(
            "attention.dismiss",
            // Hiding a row hides a question from the person: never a plugin default.
            Policy::fixed(Sensitivity::Grantable),
            move |params: Option<Value>| {
                let attention = a2.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let key = required_str(&params, "key")?;
                    Ok(json!({ "dismissed": attention.dismiss(key) }))
                }
            },
        )
        .register_with_policy(
            "attention.restore",
            Policy::fixed(Sensitivity::Grantable),
            move |params: Option<Value>| {
                let attention = a3.clone();
                async move {
                    let params = params.unwrap_or_default();
                    let key = required_str(&params, "key")?;
                    Ok(json!({ "restored": attention.restore(key) }))
                }
            },
        )
}
