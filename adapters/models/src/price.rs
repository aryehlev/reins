//! Prices in US dollars per million tokens, and the cost of a call.

use serde_json::{json, Map, Value};

/// The price of one model, in US dollars per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    /// Input tokens that were neither read from nor written to a cache.
    pub input: f64,
    /// Output tokens.
    pub output: f64,
    /// Input tokens read from the cache. Absent: the adapter's default (Anthropic: 10% of
    /// `input`; OpenAI-compatible: `input`).
    pub cache_read: Option<f64>,
    /// Input tokens written to a cache that lives five minutes. Absent: the adapter's default
    /// (Anthropic: 1.25 × `input`; OpenAI-compatible: `input`).
    pub cache_write: Option<f64>,
    /// Input tokens written to a cache that lives one hour. Absent: Anthropic 2 × `input`.
    pub cache_write_1h: Option<f64>,
    /// A higher price for requests whose prompt is longer than a threshold.
    pub long_context: Option<LongContext>,
}

/// The price of a request whose prompt (input, cache reads and cache writes together) is longer
/// than `threshold_tokens`. Cache prices follow the adapter's defaults relative to `input`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LongContext {
    /// Prompt tokens above which these prices apply to the whole request.
    pub threshold_tokens: u64,
    /// Input price above the threshold.
    pub input: f64,
    /// Output price above the threshold.
    pub output: f64,
}

impl Price {
    /// Input and output prices; cache prices take the adapter's defaults.
    pub const fn new(input: f64, output: f64) -> Self {
        Self {
            input,
            output,
            cache_read: None,
            cache_write: None,
            cache_write_1h: None,
            long_context: None,
        }
    }

    /// Set the price of cache reads.
    #[must_use]
    pub const fn with_cache_read(mut self, price: f64) -> Self {
        self.cache_read = Some(price);
        self
    }

    /// Set the price of five-minute cache writes.
    #[must_use]
    pub const fn with_cache_write(mut self, price: f64) -> Self {
        self.cache_write = Some(price);
        self
    }

    /// Set the long-context prices.
    #[must_use]
    pub const fn with_long_context(
        mut self,
        threshold_tokens: u64,
        input: f64,
        output: f64,
    ) -> Self {
        self.long_context = Some(LongContext {
            threshold_tokens,
            input,
            output,
        });
        self
    }

    /// Read `{"input": n, "output": n, "cache_read"?: n, "cache_write"?: n, "cache_write_1h"?: n,
    /// "long_context"?: {"threshold_tokens": n, "input": n, "output": n}}`.
    pub fn from_json(value: &Value) -> Result<Price, String> {
        let Value::Object(members) = value else {
            return Err(
                "a price is an object with input and output prices per million tokens".into(),
            );
        };
        known(
            members,
            &[
                "input",
                "output",
                "cache_read",
                "cache_write",
                "cache_write_1h",
                "long_context",
            ],
        )?;
        Ok(Price {
            input: required(members, "input")?,
            output: required(members, "output")?,
            cache_read: number(members, "cache_read")?,
            cache_write: number(members, "cache_write")?,
            cache_write_1h: number(members, "cache_write_1h")?,
            long_context: members
                .get("long_context")
                .map(LongContext::from_json)
                .transpose()
                .map_err(|reason| format!("long_context: {reason}"))?,
        })
    }

    /// The price as JSON, in the form [`Price::from_json`] reads.
    pub fn to_json(&self) -> Value {
        let mut members = Map::new();
        members.insert("input".into(), Value::from(self.input));
        members.insert("output".into(), Value::from(self.output));
        for (name, price) in [
            ("cache_read", self.cache_read),
            ("cache_write", self.cache_write),
            ("cache_write_1h", self.cache_write_1h),
        ] {
            if let Some(price) = price {
                members.insert(name.into(), Value::from(price));
            }
        }
        if let Some(long) = self.long_context {
            members.insert(
                "long_context".into(),
                json!({
                    "threshold_tokens": long.threshold_tokens,
                    "input": long.input,
                    "output": long.output,
                }),
            );
        }
        Value::Object(members)
    }
}

impl LongContext {
    fn from_json(value: &Value) -> Result<LongContext, String> {
        let Value::Object(members) = value else {
            return Err("must be an object with threshold_tokens, input and output".into());
        };
        known(members, &["threshold_tokens", "input", "output"])?;
        Ok(LongContext {
            threshold_tokens: members
                .get("threshold_tokens")
                .and_then(Value::as_u64)
                .ok_or("a price needs threshold_tokens, an integer >= 0")?,
            input: required(members, "input")?,
            output: required(members, "output")?,
        })
    }
}

fn known(members: &Map<String, Value>, names: &[&str]) -> Result<(), String> {
    match members.keys().find(|name| !names.contains(&name.as_str())) {
        Some(name) => Err(format!("{name} is not a member of a price")),
        None => Ok(()),
    }
}

fn required(members: &Map<String, Value>, name: &str) -> Result<f64, String> {
    number(members, name)?.ok_or_else(|| format!("a price needs {name}"))
}

fn number(members: &Map<String, Value>, name: &str) -> Result<Option<f64>, String> {
    let Some(value) = members.get(name) else {
        return Ok(None);
    };
    value
        .as_f64()
        .filter(|price| price.is_finite() && *price >= 0.0)
        .map(Some)
        .ok_or_else(|| format!("{name} must be a number >= 0 (US dollars per million tokens)"))
}

/// Token counts of one call, split the way prices are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    /// Uncached input tokens.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Input tokens read from a cache.
    pub cache_read: u64,
    /// Input tokens written to a five-minute cache.
    pub cache_write: u64,
    /// Input tokens written to a one-hour cache.
    pub cache_write_1h: u64,
}

/// How an adapter prices cache tokens whose price is not given, as multiples of the input price.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CacheDefaults {
    /// Cache reads.
    pub read: f64,
    /// Five-minute cache writes.
    pub write: f64,
    /// One-hour cache writes.
    pub write_1h: f64,
}

/// Anthropic's cache multipliers: reads 0.1 ×, five-minute writes 1.25 ×, one-hour writes 2 ×.
pub const ANTHROPIC_CACHE: CacheDefaults = CacheDefaults {
    read: 0.1,
    write: 1.25,
    write_1h: 2.0,
};

/// Without other information cached tokens cost what input tokens cost.
pub const PLAIN_CACHE: CacheDefaults = CacheDefaults {
    read: 1.0,
    write: 1.0,
    write_1h: 1.0,
};

/// The cost of `tokens` at `price` in US dollars, rounded to 1e-10.
pub fn cost(price: &Price, tokens: &Tokens, defaults: CacheDefaults) -> f64 {
    let prompt = tokens.input + tokens.cache_read + tokens.cache_write + tokens.cache_write_1h;
    let (input, output, cache_read, cache_write, cache_write_1h) = match price.long_context {
        Some(long) if prompt > long.threshold_tokens => (
            long.input,
            long.output,
            long.input * defaults.read,
            long.input * defaults.write,
            long.input * defaults.write_1h,
        ),
        _ => (
            price.input,
            price.output,
            price.cache_read.unwrap_or(price.input * defaults.read),
            price.cache_write.unwrap_or(price.input * defaults.write),
            price
                .cache_write_1h
                .unwrap_or(price.input * defaults.write_1h),
        ),
    };
    let dollars = (tokens.input as f64 * input
        + tokens.output as f64 * output
        + tokens.cache_read as f64 * cache_read
        + tokens.cache_write as f64 * cache_write
        + tokens.cache_write_1h as f64 * cache_write_1h)
        / 1_000_000.0;
    (dollars * 1e10).round() / 1e10
}

/// The built-in Anthropic price table (first-party API, standard speed, US dollars per million
/// tokens). Unknown models have no price, and their calls report no cost.
pub fn anthropic_price(model: &str) -> Option<Price> {
    let price = match model {
        "claude-fable-5-2" | "claude-mythos-5-2" => Price::new(8.0, 40.0).with_cache_read(0.20),
        "claude-fable-5-1" | "claude-mythos-5-1" => Price::new(10.0, 50.0).with_cache_read(0.25),
        "claude-fable-5" | "claude-mythos-5" => Price::new(10.0, 50.0),
        "claude-opus-5-5" => Price::new(4.0, 20.0).with_cache_read(0.20),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" => {
            Price::new(5.0, 25.0)
        }
        "claude-sonnet-5-5" => Price::new(2.0, 10.0).with_cache_read(0.10),
        "claude-sonnet-5" => Price::new(2.0, 10.0),
        "claude-sonnet-4-6" => Price::new(3.0, 15.0),
        "claude-haiku-5-5" => Price::new(0.10, 0.50).with_long_context(100_000, 0.50, 2.50),
        "claude-haiku-4-5" => Price::new(1.0, 5.0),
        _ => return None,
    };
    Some(price)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_with_defaults_and_explicit_cache_prices() {
        let tokens = Tokens {
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 400_000,
            cache_write_1h: 0,
        };
        let opus = anthropic_price("claude-opus-5-5").unwrap();
        // 4 + 2 + 0.4 + 0.4 × 5
        assert_eq!(cost(&opus, &tokens, ANTHROPIC_CACHE), 8.4);
        let opus5 = anthropic_price("claude-opus-5").unwrap();
        // 5 + 2.5 + 2 × 0.5 + 0.4 × 6.25
        assert_eq!(cost(&opus5, &tokens, ANTHROPIC_CACHE), 11.0);
        assert_eq!(
            cost(
                &Price::new(1.0, 2.0),
                &Tokens {
                    input: 10,
                    output: 0,
                    cache_read: 10,
                    ..Tokens::default()
                },
                PLAIN_CACHE
            ),
            0.00002
        );
        let one_hour = Tokens {
            cache_write_1h: 1_000_000,
            ..Tokens::default()
        };
        assert_eq!(cost(&opus, &one_hour, ANTHROPIC_CACHE), 8.0);
    }

    #[test]
    fn the_table_matches_the_published_prices() {
        for (model, input, output, cache_read) in [
            ("claude-fable-5-2", 8.0, 40.0, 0.20),
            ("claude-mythos-5-2", 8.0, 40.0, 0.20),
            ("claude-fable-5-1", 10.0, 50.0, 0.25),
            ("claude-mythos-5-1", 10.0, 50.0, 0.25),
            ("claude-fable-5", 10.0, 50.0, 1.0),
            ("claude-mythos-5", 10.0, 50.0, 1.0),
            ("claude-opus-5-5", 4.0, 20.0, 0.20),
            ("claude-opus-5", 5.0, 25.0, 0.5),
            ("claude-sonnet-5-5", 2.0, 10.0, 0.10),
            ("claude-sonnet-5", 2.0, 10.0, 0.2),
            ("claude-haiku-5-5", 0.10, 0.50, 0.01),
            ("claude-opus-4-8", 5.0, 25.0, 0.5),
            ("claude-sonnet-4-6", 3.0, 15.0, 0.3),
            ("claude-haiku-4-5", 1.0, 5.0, 0.1),
        ] {
            // 100,000 tokens of each kind (below every long-context threshold): a tenth of the
            // price per million.
            let price = anthropic_price(model).unwrap();
            let tenth = |field: fn(&mut Tokens)| {
                let mut tokens = Tokens::default();
                field(&mut tokens);
                cost(&price, &tokens, ANTHROPIC_CACHE) * 10.0
            };
            let close = |left: f64, right: f64| (left - right).abs() < 1e-9;
            assert!(close(tenth(|t| t.input = 100_000), input), "{model}");
            assert!(close(tenth(|t| t.output = 100_000), output), "{model}");
            assert!(
                close(tenth(|t| t.cache_read = 100_000), cache_read),
                "{model}"
            );
            assert!(
                close(tenth(|t| t.cache_write = 100_000), input * 1.25),
                "{model}"
            );
        }
        assert_eq!(anthropic_price("claude-opus-5-5-20260401"), None);
        assert_eq!(anthropic_price("gpt-x"), None);
    }

    #[test]
    fn long_prompts_switch_to_the_long_context_price() {
        let haiku = anthropic_price("claude-haiku-5-5").unwrap();
        let short = Tokens {
            input: 100_000,
            output: 1_000_000,
            ..Tokens::default()
        };
        assert_eq!(cost(&haiku, &short, ANTHROPIC_CACHE), 0.51);
        let long = Tokens {
            input: 100_001,
            output: 1_000_000,
            ..Tokens::default()
        };
        assert_eq!(cost(&haiku, &long, ANTHROPIC_CACHE), 2.5500005);
    }

    #[test]
    fn prices_from_json() {
        let price =
            Price::from_json(&json!({"input": 3, "output": 15, "cache_read": 0.3})).unwrap();
        assert_eq!(price, Price::new(3.0, 15.0).with_cache_read(0.3));
        assert_eq!(Price::from_json(&price.to_json()).unwrap(), price);
        assert_eq!(
            Price::from_json(&Price::new(1.0, 2.0).with_cache_write(3.0).to_json()).unwrap(),
            Price::new(1.0, 2.0).with_cache_write(3.0)
        );
        let long = json!({"input": 1.0, "output": 2.0, "cache_read": 0.5,
            "long_context": {"threshold_tokens": 200_000, "input": 2.0, "output": 3.0}});
        let price = Price::new(1.0, 2.0)
            .with_cache_read(0.5)
            .with_long_context(200_000, 2.0, 3.0);
        assert_eq!(price.to_json(), long);
        assert_eq!(Price::from_json(&long).unwrap(), price);
        for bad in [
            json!(3),
            json!({"input": 3}),
            json!({"input": 3, "output": "15"}),
            json!({"input": 3, "output": 1, "per": "token"}),
            json!({"input": 3, "output": 1, "long_context": null}),
            json!({"input": 3, "output": 1, "long_context": {"input": 6, "output": 2}}),
            json!({"input": 3, "output": 1, "long_context": {"threshold_tokens": 9, "input": 6}}),
            json!({"input": 3, "output": 1,
                   "long_context": {"threshold_tokens": -1, "input": 6, "output": 2}}),
            json!({"input": 3, "output": 1,
                   "long_context": {"threshold_tokens": 9, "input": 6, "output": 2, "cache_read": 1}}),
        ] {
            assert!(Price::from_json(&bad).is_err(), "{bad}");
        }
    }
}
