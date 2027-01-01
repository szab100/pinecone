//! The result of replaying a script over a whole series of bars.

use pine_broker::Broker;
use pine_core::{
    AlertCondition, AlertConditionOutput, Indicator, Input, InputOutput, LogEntry, LogOutput,
    MetadataOutput, PineOutput, Plot, PlotOutput,
};
use std::collections::BTreeMap;

/// What a full replay produced. Owns its data, so the `Script` is dropped once
/// [`Script::run`] returns.
pub struct Run<O: PineOutput> {
    /// What each bar produced; [`RunResult::collect`] turns these into columns.
    pub outputs: Vec<O>,
    /// The broker the script traded against, or `None` if it declared no
    /// `strategy`. Ask it for the [`Backtest`](pine_broker::Backtest).
    pub broker: Option<Box<dyn Broker>>,
}

/// A run's per-bar outputs turned into columns.
///
/// Drawings are missing because the output traits expose labels, lines and
/// boxes only by id, so there is no way to enumerate what a bar created.
#[derive(Debug, Clone, Default)]
pub struct RunResult {
    pub bars: usize,
    /// Plotted values by title, one slot per bar; `None` where the plot was na.
    pub plots: BTreeMap<String, Vec<Option<f64>>>,
    pub logs: Vec<LogEntry>,
    pub alerts: Vec<AlertCondition>,
    pub indicator: Option<Indicator>,
    pub inputs: Vec<Input>,
}

impl RunResult {
    /// Transpose the per-bar outputs [`crate::Script::run`] returns.
    pub fn collect<O>(outputs: &[O]) -> Self
    where
        O: PlotOutput + LogOutput + AlertConditionOutput + MetadataOutput + InputOutput,
    {
        let mut result = Self::default();

        for output in outputs {
            result.push_bar(output.plots());
            result.logs.extend(output.get_logs().iter().cloned());
        }

        // These describe the script, not a bar, so the last word wins.
        if let Some(last) = outputs.last() {
            result.alerts = last.alertconditions().to_vec();
            result.inputs = last.inputs().to_vec();
            result.indicator = last.indicator().cloned();
        }

        result
    }

    /// Append one bar, padding every column so titles stay aligned whether a
    /// plot starts late or stops early.
    fn push_bar(&mut self, plots: &[Plot]) {
        for plot in plots {
            let column = self.plots.entry(plot.title.clone()).or_default();
            column.resize(self.bars, None);
            column.push((!plot.series.is_nan()).then_some(plot.series));
        }

        self.bars += 1;

        for column in self.plots.values_mut() {
            column.resize(self.bars, None);
        }
    }

    /// The values plotted under `title`, or `None` if nothing plotted it.
    pub fn plot(&self, title: &str) -> Option<&[Option<f64>]> {
        self.plots.get(title).map(Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plot(title: &str, series: f64) -> Plot {
        Plot {
            series,
            title: title.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn columns_line_up_with_bars() {
        let mut run = RunResult::default();
        run.push_bar(&[plot("a", 1.0)]);
        run.push_bar(&[plot("a", 2.0)]);

        assert_eq!(run.bars, 2);
        assert_eq!(run.plot("a"), Some([Some(1.0), Some(2.0)].as_slice()));
    }

    #[test]
    fn na_becomes_a_gap() {
        let mut run = RunResult::default();
        run.push_bar(&[plot("a", f64::NAN)]);
        run.push_bar(&[plot("a", 2.0)]);

        assert_eq!(run.plot("a"), Some([None, Some(2.0)].as_slice()));
    }

    #[test]
    fn a_plot_appearing_late_is_padded_at_the_front() {
        let mut run = RunResult::default();
        run.push_bar(&[plot("a", 1.0)]);
        run.push_bar(&[plot("a", 2.0), plot("b", 9.0)]);

        assert_eq!(run.plot("a"), Some([Some(1.0), Some(2.0)].as_slice()));
        assert_eq!(run.plot("b"), Some([None, Some(9.0)].as_slice()));
    }

    #[test]
    fn a_plot_that_stops_is_padded_at_the_end() {
        let mut run = RunResult::default();
        run.push_bar(&[plot("a", 1.0)]);
        run.push_bar(&[]);

        assert_eq!(run.plot("a"), Some([Some(1.0), None].as_slice()));
        assert_eq!(run.bars, 2);
    }

    #[test]
    fn an_unplotted_title_is_absent() {
        let run = RunResult::default();
        assert!(run.plot("nope").is_none());
    }

    #[test]
    fn with_broker_swaps_the_broker_factory() {
        use crate::broker::{Broker, BrokerConfig, BrokerFactory, DefaultBrokerFactory};
        use crate::core::DefaultPineOutput;
        use crate::ScriptBuilder;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // A factory that records how often it is asked to build, then defers to
        // the built-in one so the strategy still runs.
        struct CountingFactory(Arc<AtomicUsize>);
        impl BrokerFactory for CountingFactory {
            fn build(&self, config: &BrokerConfig) -> Box<dyn Broker> {
                self.0.fetch_add(1, Ordering::SeqCst);
                DefaultBrokerFactory.build(config)
            }
        }

        let source = r#"
//@version=5
strategy("t", initial_capital = 10000)
if bar_index == 1
    strategy.entry("Long", strategy.long)
"#;
        let calls = Arc::new(AtomicUsize::new(0));
        let run = ScriptBuilder::<DefaultPineOutput>::with_code(source)
            .with_data(crate::data::synthetic(5))
            .with_broker(Box::new(CountingFactory(Arc::clone(&calls))))
            .compile()
            .expect("compile")
            .run()
            .expect("run");

        // The strategy traded against our broker, built once and lazily.
        assert!(run.broker.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn backtest_reports_the_halt_bar() {
        use crate::core::DefaultPineOutput;
        use crate::ScriptBuilder;

        // A short into a rising market draws down fast; a tight max_drawdown
        // halts the run, and the Backtest records the bar it died on.
        let halting = r#"
//@version=5
strategy("t", initial_capital = 10000)
strategy.risk.max_drawdown(50, strategy.cash)
if bar_index == 1
    strategy.entry("S", strategy.short, qty = 100)
"#;
        let run = ScriptBuilder::<DefaultPineOutput>::with_code(halting)
            .with_data(crate::data::synthetic(10))
            .compile()
            .expect("compile")
            .run()
            .expect("run");
        let backtest = run.broker.expect("strategy").backtest();
        assert!(backtest.halted.is_some());

        // A strategy that simply stops trading is not halted.
        let quiet = r#"
//@version=5
strategy("t", initial_capital = 10000)
if bar_index == 1
    strategy.entry("L", strategy.long, qty = 1)
"#;
        let run = ScriptBuilder::<DefaultPineOutput>::with_code(quiet)
            .with_data(crate::data::synthetic(10))
            .compile()
            .expect("compile")
            .run()
            .expect("run");
        let backtest = run.broker.expect("strategy").backtest();
        assert_eq!(backtest.halted, None);
    }

    #[test]
    fn margin_is_full_by_default_from_v6() {
        use crate::core::DefaultPineOutput;
        use crate::ScriptBuilder;

        // Ten times what the account holds: refused under 100% margin, filled
        // when there is none.
        for (version, declared, filled) in [
            (5, "", true),
            (6, "", false),
            (6, ", margin_long = 0", true),
        ] {
            let source = format!(
                "//@version={version}\nstrategy(\"t\", initial_capital = 100{declared})\n\
                 if bar_index == 1\n    strategy.entry(\"L\", strategy.long, qty = 1000 / close)\n"
            );
            let run = ScriptBuilder::<DefaultPineOutput>::with_code(&source)
                .with_data(crate::data::synthetic(5))
                .compile()
                .expect("compile")
                .run()
                .expect("run");
            let trades = run.broker.expect("strategy").backtest().trades;
            assert_eq!(!trades.is_empty(), filled, "v{version}{declared}");
        }
    }

    #[test]
    fn dates_are_read_on_the_exchange() {
        use crate::core::DefaultPineOutput;
        use crate::ScriptBuilder;

        // 2026-01-06 14:30 UTC is 09:30 in New York.
        let source = "//@version=6\nindicator(\"t\")\n\
             t = timestamp(2026, 1, 6, 9, 30)\n\
             log.info(str.tostring(hour(t)) + \" \" + str.tostring(hour(t, \"UTC\")))\n";
        let mut data = crate::data::synthetic(1);
        data.syminfo.timezone = "America/New_York".into();
        let run = ScriptBuilder::<DefaultPineOutput>::with_code(source)
            .with_data(data)
            .compile()
            .expect("compile")
            .run()
            .expect("run");
        assert_eq!(RunResult::collect(&run.outputs).logs[0].message, "9 14");
    }

    /// The `log.info` lines of a script over half-hour bars in New York, from
    /// Tuesday 2026-01-06 08:30 there.
    fn half_hours(body: &str, bars: usize) -> Vec<String> {
        use crate::core::DefaultPineOutput;
        use crate::ScriptBuilder;

        let mut data = crate::data::synthetic(bars);
        data.syminfo.timezone = "America/New_York".into();
        for (i, bar) in data.bars.iter_mut().enumerate() {
            bar.time = 1_767_706_200_000 + i as i64 * 1_800_000;
        }
        let source = format!("//@version=6\nindicator(\"t\")\n{body}\n");
        let run = ScriptBuilder::<DefaultPineOutput>::with_code(&source)
            .with_data(data)
            .with_timeframe("30".parse().unwrap())
            .compile()
            .expect("compile")
            .run()
            .expect("run");
        RunResult::collect(&run.outputs)
            .logs
            .into_iter()
            .map(|log| log.message)
            .collect()
    }

    #[test]
    fn time_is_na_outside_the_session() {
        let body = "if not na(time(timeframe.period, \"0930-1030\"))\n    log.info(str.tostring(hour * 100 + minute))";
        assert_eq!(half_hours(body, 8), ["930", "1000"]);
        // Tuesday is day 3.
        for (days, count) in [(":3", 2), (":246", 0)] {
            let body =
                format!("if not na(time(\"30\", \"0930-1030{days}\"))\n    log.info(\"in\")");
            assert_eq!(half_hours(&body, 8).len(), count, "{days}");
        }
        // Read in another zone, and over midnight.
        let body = "if not na(time(\"30\", session = \"1400-1500\", timezone = \"UTC\"))\n    log.info(str.tostring(hour * 100 + minute))";
        assert_eq!(half_hours(body, 8), ["900", "930"]);
        let body = "if not na(time_close(\"30\", \"2300-0900\"))\n    log.info(str.tostring(hour * 100 + minute))";
        assert_eq!(half_hours(body, 8), ["830"]);
    }

    #[test]
    fn time_of_a_longer_timeframe_changes_once_a_period() {
        // 08:30 Tuesday to 08:30 Thursday.
        let body = "if ta.change(time(\"D\")) != 0\n    log.info(str.tostring(dayofmonth) + \" \" + str.tostring(hour))";
        assert_eq!(half_hours(body, 97), ["7 0", "8 0"]);
        let body = "if bar_index == 0\n    log.info(str.tostring(hour(time(\"60\"))) + \" \" + str.tostring(dayofweek(time(\"W\"))) + \" \" + str.tostring(dayofmonth(time(\"M\"))))";
        assert_eq!(half_hours(body, 1), ["8 2 1"]);
    }
}
