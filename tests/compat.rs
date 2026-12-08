//! TradingView idioms that real scripts depend on.

use pine_core::{DefaultPineOutput, PlotOutput};
use pine_lang::ScriptBuilder;

fn run(source: &str, bars: usize) -> Vec<DefaultPineOutput> {
    ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_data(pine_data::synthetic(bars))
        .compile()
        .unwrap()
        .run()
        .unwrap()
        .outputs
}

#[test]
fn hex_color_literals_are_colors() {
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(close, color=#ff6d00)\nplot(open, color=#2962ff80)\nhline(0, color=#787b86)\n",
        3,
    );
    let plots = out.last().unwrap().plots();
    let c = plots[0].color.as_ref().unwrap();
    assert_eq!((c.r, c.g, c.b, c.t), (0xff, 0x6d, 0x00, 0));
    let c = plots[1].color.as_ref().unwrap();
    assert_eq!((c.r, c.g, c.b), (0x29, 0x62, 0xff));
    assert_eq!(c.t, 50, "alpha 0x80 is about half transparent");
}

#[test]
fn ta_tr_is_a_value_and_a_function() {
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(ta.tr, \"value\")\nplot(ta.tr(false), \"call\")\nplot(ta.sma(ta.tr, 3), \"avg\")\n",
        30,
    );
    for bar in &out {
        let plots = bar.plots();
        let (value, call) = (plots[0].series, plots[1].series);
        assert!(
            value == call || (value.is_nan() && call.is_nan()),
            "{value} vs {call}"
        );
    }
    assert!(out.last().unwrap().plots()[2].series.is_finite());
}

#[test]
fn ta_tr_handles_the_first_bar_as_tradingview_does() {
    // No previous close: ta.tr / ta.tr(false) are na, ta.tr(true) is high - low.
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(ta.tr)\nplot(ta.tr(false))\nplot(ta.tr(true))\nplot(high - low)\n",
        2,
    );
    let first = out[0].plots();
    assert!(first[0].series.is_nan());
    assert!(first[1].series.is_nan());
    assert_eq!(first[2].series, first[3].series);
    assert!(out[1].plots()[0].series.is_finite());
}

#[test]
fn comparisons_ignore_float_rounding() {
    // 0.1 + 0.2 is 0.30000000000000004 in floating point; TradingView treats it as 0.3.
    let out = run(
        "//@version=5\nindicator(\"t\")\nx = 0.1 + 0.2\nplot(x < 0.3 ? 1 : 0, \"lt\")\nplot(x > 0.3 ? 1 : 0, \"gt\")\nplot(x == 0.3 ? 1 : 0, \"eq\")\nplot(x >= 0.3 ? 1 : 0, \"ge\")\nplot(0.29 < 0.3 ? 1 : 0, \"real\")\n",
        2,
    );
    let p = out.last().unwrap().plots();
    let v: Vec<f64> = p.iter().map(|p| p.series).collect();
    assert_eq!(v, vec![0.0, 0.0, 1.0, 1.0, 1.0]);
}

/// A feed that grows as bars close, as a live host's does.
#[derive(Clone)]
struct GrowingFeed(std::rc::Rc<std::cell::RefCell<(pine_core::Data, u64)>>);

impl pine_core::DataProvider for GrowingFeed {
    fn request(
        &self,
        symbol: &str,
        timeframe: pine_core::Timeframe,
    ) -> Result<pine_core::Data, pine_core::ProviderError> {
        let data = self.0.borrow().0.clone();
        let last = data.bars.last().map(|b| b.time);
        let tf = timeframe.to_millis().unwrap();
        let mut resampled = pine_data::StaticProvider::new(data).request(symbol, timeframe)?;
        // Serve finished bars only: the newest one is unfinished until its last minute has closed.
        if last.is_some_and(|t| (t + 60_000) % tf != 0) {
            resampled.bars.pop();
        }
        Ok(resampled)
    }
    fn version(&self) -> u64 {
        self.0.borrow().1
    }
}

#[test]
fn request_security_follows_a_growing_feed() {
    // 1-minute bars; the script reads the 5-minute close.
    let source = "//@version=5\nindicator(\"t\")\nplot(request.security(syminfo.tickerid, \"5\", close), \"htf\")\n";
    let rows: Vec<pine_core::Ohlcv> = (0..60)
        .map(|i| {
            let close = 100.0 + i as f64;
            pine_core::Ohlcv {
                time: i * 60_000,
                open: close,
                high: close + 1.0,
                low: close - 1.0,
                close,
                volume: 1.0,
            }
        })
        .collect();
    let data = |n: usize| pine_core::Data::from_ohlcv(rows[..n].to_vec());
    let timeframe: pine_core::Timeframe = "1".parse().unwrap();

    // Replayed from scratch over all 60 bars.
    let full = ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_timeframe(timeframe.clone())
        .with_request_provider(Box::new(pine_data::StaticProvider::new(data(60))))
        .with_data(data(60))
        .compile()
        .unwrap()
        .run()
        .unwrap()
        .outputs;

    // Started on 50 bars, then fed the last 10 one by one while the feed grows.
    let feed = GrowingFeed(std::rc::Rc::new(std::cell::RefCell::new((data(50), 0))));
    let mut script = ScriptBuilder::<DefaultPineOutput>::with_code(source)
        .with_timeframe(timeframe)
        .with_request_provider(Box::new(feed.clone()))
        .with_data(data(50))
        .compile()
        .unwrap();
    let bars = data(60).bars;
    let mut incremental = Vec::new();
    for (i, bar) in bars.iter().enumerate() {
        if i >= 50 {
            *feed.0.borrow_mut() = (data(i + 1), i as u64);
        }
        incremental.push(script.execute(bar, bars.last()).unwrap().plots()[0].series);
    }
    let replayed: Vec<f64> = full.iter().map(|o| o.plots()[0].series).collect();
    assert_eq!(incremental[50..], replayed[50..]);
}

#[test]
fn several_statements_on_one_line() {
    let out = run(
        "//@version=6\nindicator(\"t\")\nf(series float src, simple int len) =>\n    var int n = 0, var float total = 0.0\n    n += 1, total += src\n    total / n + len * 0\nfloat a = 1.0, float b = 2.0\nplot(f(close, 3))\nplot(a + b)\n",
        5,
    );
    let last = out.last().unwrap().plots();
    let closes: Vec<f64> = out.iter().map(|o| o.plots()[0].series).collect();
    assert!(closes.iter().all(|v| v.is_finite()));
    assert_eq!(last[1].series, 3.0);
}

#[test]
fn user_functions_take_named_arguments() {
    let out = run(
        "//@version=6\nindicator(\"t\")\nf(a, b = 10, c = 100) => a + b * 2 + c * 3\nplot(f(1, c = 5))\nplot(f(b = 2, a = 1))\nplot(f(1, 2, 3))\n",
        1,
    );
    let p = out[0].plots();
    assert_eq!((p[0].series, p[1].series, p[2].series), (36.0, 305.0, 14.0));
}

#[test]
fn bad_named_arguments_to_user_functions_are_errors() {
    for source in [
        "//@version=6\nindicator(\"t\")\nf(a) => a\nplot(f(nope = 1))\n",
        "//@version=6\nindicator(\"t\")\nf(a) => a\nplot(f(1, a = 2))\n",
    ] {
        let script = ScriptBuilder::<DefaultPineOutput>::with_code(source).with_data(pine_data::synthetic(1)).compile();
        assert!(script.is_err() || script.unwrap().run().is_err(), "{source}");
    }
}

#[test]
fn a_qualifier_may_follow_var() {
    let out = run("//@version=6\nindicator(\"t\")\nvar simple float p = 2.5\nplot(p)\n", 2);
    assert_eq!(out[1].plots()[0].series, 2.5);
}

#[test]
fn a_cast_may_start_a_line() {
    let out = run(
        "//@version=6\nindicator(\"t\")\nf(int n) =>\n    if n < 0\n        float(na)\n    else\n        float(n) * 2\nplot(f(3))\nplot(f(-1))\n",
        1,
    );
    let p = out[0].plots();
    assert_eq!(p[0].series, 6.0);
    assert!(p[1].series.is_nan());
}



#[test]
fn if_ending_a_function_is_its_result() {
    let out = run(
        "//@version=6\nindicator(\"t\")\nf(int n) =>\n    if n < 0\n        1.0\n    else if n == 0\n        5.0\n    else\n        n * 2.0\nplot(f(3))\nplot(f(0))\nplot(f(-2))\ng(int n) =>\n    if n > 0\n        7.0\nplot(g(-1))\n",
        1,
    );
    let p = out[0].plots();
    assert_eq!((p[0].series, p[1].series, p[2].series), (6.0, 5.0, 1.0));
    assert!(p[3].series.is_nan(), "no branch ran");
}

#[test]
fn statements_in_a_function_run_once() {
    let out = run(
        "//@version=6\nindicator(\"t\")\nvar a = array.new_float()\nf() =>\n    array.push(a, 1.0)\n    array.size(a)\nplot(f())\n",
        3,
    );
    let sizes: Vec<f64> = out.iter().map(|o| o.plots()[0].series).collect();
    assert_eq!(sizes, vec![1.0, 2.0, 3.0]);
}

#[test]
fn fills_know_the_plots_and_hlines_they_join() {
    use pine_core::{FillOutput, FillRef};
    let out = run(
        "//@version=5\nindicator(\"t\")\nplot(close)\np1 = plot(high)\np2 = plot(low)\nh1 = hline(1)\nh2 = hline(2)\nfill(p1, p2, color = close > open ? color.green : color.red)\nfill(h1, h2)\n",
        3,
    );
    let fills = out.last().unwrap().fills();
    assert_eq!(fills.len(), 2);
    assert_eq!((fills[0].id1, fills[0].id2), (Some(FillRef::Plot(1)), Some(FillRef::Plot(2))));
    assert!(matches!((fills[1].id1, fills[1].id2), (Some(FillRef::Hline(a)), Some(FillRef::Hline(b))) if a != b));
    assert!(fills[0].color.is_some());
}

#[test]
fn arrays_of_drawing_objects() {
    let out = run(
        "//@version=5\nindicator(\"t\", overlay = true)\nvar boxes = array.new<box>()\nvar lines = array.new<line>()\nvar labels = array.new<label>()\nif barstate.islast\n    array.push(boxes, box.new(bar_index - 1, high, bar_index, low))\nplot(array.size(boxes))\n",
        5,
    );
    assert!(!out.is_empty());
}
