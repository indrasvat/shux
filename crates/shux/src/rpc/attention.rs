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
    let builder = by_key(
        builder,
        "attention.dismiss",
        "dismissed",
        attention.clone(),
        Attention::dismiss,
    );
    let builder = by_key(
        builder,
        "attention.restore",
        "restored",
        attention.clone(),
        Attention::restore,
    );
    builder.register_with_policy(
        "attention.list",
        Policy::fixed(Sensitivity::ContentRead),
        move |_params: Option<Value>| {
            let (attention, bus) = (attention.clone(), bus.clone());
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
}

/// A method that acts on one row's `key`. Hiding a row hides a question from
/// the person, so no plugin may by default.
fn by_key(
    builder: shux_rpc::RouterBuilder,
    method: &'static str,
    field: &'static str,
    attention: Attention,
    act: fn(&Attention, &str) -> bool,
) -> shux_rpc::RouterBuilder {
    builder.register_with_policy(
        method,
        Policy::fixed(Sensitivity::Grantable),
        move |params: Option<Value>| {
            let attention = attention.clone();
            async move {
                let params = params.unwrap_or_default();
                let key = required_str(&params, "key")?;
                Ok(json!({ field: act(&attention, key) }))
            }
        },
    )
}
