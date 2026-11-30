use agent_client_protocol::v1::schema::Usage as TurnTokens;

use crate::{
    config::{Price, Prices},
    matara::Usage,
};

#[derive(Debug, Clone)]
pub enum Spend {
    Reported,
    Priced(Prices),
}

#[derive(Debug)]
pub struct Meter {
    price: Option<Price>,
    priced: bool,
    model: String,
    reported_total: f64,
    latest_total: Option<f64>,
    tokens: Option<TurnTokens>,
}

impl Meter {
    pub fn new(spend: &Spend, model: &str) -> Self {
        let (price, priced) = match spend {
            Spend::Reported => (None, false),
            Spend::Priced(prices) => (prices.get(model).copied(), true),
        };
        if priced && price.is_none() {
            tracing::warn!(
                model,
                "no price for this model; its turns are reported at $0"
            );
        }
        Meter {
            price,
            priced,
            model: model.to_owned(),
            reported_total: 0.0,
            latest_total: None,
            tokens: None,
        }
    }

    pub fn cost_so_far(&mut self, cumulative_usd: f64) {
        self.latest_total = Some(cumulative_usd);
    }

    pub fn turn_tokens(&mut self, tokens: Option<TurnTokens>) {
        self.tokens = tokens;
    }

    pub fn end_turn(&mut self) -> Usage {
        let t = self.tokens.take();
        let input = t.as_ref().map_or(0, |t| t.input_tokens);
        let output = t.as_ref().map_or(0, |t| t.output_tokens);
        let cache_read = t.as_ref().and_then(|t| t.cached_read_tokens).unwrap_or(0);
        let cache_write = t.as_ref().and_then(|t| t.cached_write_tokens).unwrap_or(0);
        let cost_usd = if self.priced {
            self.price.map_or(0.0, |p| {
                let per = |n: u64, usd: f64| n as f64 * usd / 1_000_000.0;
                per(input, p.input)
                    + per(cache_read, p.cached_input.unwrap_or(p.input))
                    + per(cache_write, p.cache_write.unwrap_or(p.input))
                    + per(output, p.output)
            })
        } else {
            match self.latest_total.take() {
                Some(total) => {
                    let delta = (total - self.reported_total).max(0.0);
                    self.reported_total = self.reported_total.max(total);
                    delta
                }
                None => 0.0,
            }
        };
        if self.priced {
            tracing::debug!(model = %self.model, "turn cost estimated from tokens");
        }
        Usage {
            cost_usd,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            estimate: self.priced,
            model: self.model.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: u64, output: u64, cached: u64) -> TurnTokens {
        TurnTokens::new(input + output + cached, input, output).cached_read_tokens(cached)
    }

    #[test]
    fn reports_the_difference_of_a_cumulative_cost() {
        let mut m = Meter::new(&Spend::Reported, "m");
        m.cost_so_far(0.10);
        m.cost_so_far(0.25);
        let u = m.end_turn();
        assert!((u.cost_usd - 0.25).abs() < 1e-12 && !u.estimate);
        assert_eq!(m.end_turn().cost_usd, 0.0);
        m.cost_so_far(0.40);
        assert!((m.end_turn().cost_usd - 0.15).abs() < 1e-12);
    }

    #[test]
    fn prices_tokens_from_the_table_as_an_estimate() {
        let prices = Prices::from([(
            "m".to_owned(),
            Price {
                input: 2.0,
                cached_input: Some(0.5),
                cache_write: None,
                output: 10.0,
            },
        )]);
        let mut m = Meter::new(&Spend::Priced(prices.clone()), "m");
        m.turn_tokens(Some(tokens(1_000, 100, 2_000)));
        let u = m.end_turn();
        assert!(
            (u.cost_usd - (0.002 + 0.001 + 0.001)).abs() < 1e-12,
            "{u:?}"
        );
        assert!(u.estimate);
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.cache_read_tokens),
            (1_000, 100, 2_000)
        );
        let mut unknown = Meter::new(&Spend::Priced(prices), "other");
        unknown.turn_tokens(Some(tokens(1_000, 100, 0)));
        assert_eq!(unknown.end_turn().cost_usd, 0.0);
    }

    #[test]
    fn reports_zero_when_nothing_is_sent() {
        let u = Meter::new(&Spend::Reported, "m").end_turn();
        assert_eq!(
            u,
            Usage {
                model: "m".into(),
                ..Usage::default()
            }
        );
    }
}
