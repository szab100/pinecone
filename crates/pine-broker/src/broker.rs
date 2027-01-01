//! The accounting half of the simulator: order book, position, trades, equity.
//!
//! A bar does not say what happened first inside it, so a path is assumed, as
//! TradingView does: from the open to the nearer of high and low, then to the
//! other, then to the close. Resting orders fill in the order that path reaches
//! them, and an exit only sees the part after its entry filled.
//!
//! Venue-independent — the only pluggable part is the [`FillModel`]. Trades are
//! paired first-in-first-out: closing reduces the oldest open lots first, which
//! is what `strategy.closedtrades` reports. An order that names an entry is
//! sized by what that entry still has open, and under `close_entries_rule =
//! "ANY"` also takes that entry's lots.

use crate::{
    Broker, Commission, Direction, EntryFilter, Exit, FillModel, OcaType, Order, OrderKind,
    Position, RiskRule, RiskType, Sizing, Stats, Trade,
};
use chrono::{DateTime, Datelike};
use chrono_tz::Tz;
use pine_core::{Bar, Timeframe};
use std::collections::HashMap;

/// The prices a bar is assumed to pass through. A point on the way is given as
/// `0.0..=3.0`: the leg it is on plus how far along that leg.
fn path(bar: &Bar) -> [f64; 4] {
    if bar.high - bar.open < bar.open - bar.low {
        [bar.open, bar.high, bar.low, bar.close]
    } else {
        [bar.open, bar.low, bar.high, bar.close]
    }
}

fn price_at(path: &[f64; 4], at: f64) -> f64 {
    let leg = (at.floor() as usize).min(2);
    path[leg] + (path[leg + 1] - path[leg]) * (at - leg as f64)
}

/// When the path first reaches `level`, rising to it (`up`) or falling.
fn reaches(path: &[f64; 4], level: f64, up: bool) -> Option<f64> {
    let past = |price: f64| if up { price >= level } else { price <= level };
    if past(path[0]) {
        return Some(0.0);
    }
    (0..3)
        .find(|&i| past(path[i + 1]))
        .map(|i| i as f64 + (level - path[i]) / (path[i + 1] - path[i]))
}

/// When along `bar`'s path `order` would fill; last if it would not.
fn reach_of(order: &Order, bar: &Bar) -> f64 {
    let buys = order.direction == Direction::Long;
    let reached = match order.kind {
        OrderKind::Market => Some(0.0),
        OrderKind::Limit(level) => reaches(&path(bar), level, !buys),
        OrderKind::Stop(level) | OrderKind::StopLimit { stop: level, .. } => {
            reaches(&path(bar), level, buys)
        }
    };
    reached.unwrap_or(f64::INFINITY)
}

/// What a bar did to one exit: where it filled, and its trailing stop's state.
struct Walk {
    /// The point on the path and the fill price.
    hit: Option<(f64, f64)>,
    activated: bool,
    peak: Option<f64>,
}

/// What one entry id still has open. The same as its lots under `"ANY"`; under
/// FIFO the lots closed for it may be another entry's.
struct Claim {
    id: String,
    size: f64,
    price: f64,
    /// The bar it filled on, and where on that bar's path.
    bar: u64,
    at: f64,
}

pub struct BarBroker<F: FillModel> {
    fills: F,
    commission: Option<Commission>,
    /// How an order without an explicit `qty` is sized.
    sizing: Sizing,
    /// Maximum concurrent open entries in one direction (`pyramiding`).
    max_entries: usize,
    /// Tick size, so `strategy.exit` distances given in ticks become prices.
    mintick: f64,
    /// Also fill orders at the close of the bar that submits them.
    orders_on_close: bool,
    /// Percent of a long / short position's value that equity must cover.
    margin_long: Option<f64>,
    margin_short: Option<f64>,
    /// Smallest order size, to which entries and a margin call's quantity are
    /// cut; 0 leaves them as calculated.
    mincontract: f64,
    /// Money per contract for each point of price (`syminfo.pointvalue`).
    point: f64,
    /// Closing orders that name an entry take that entry's lots, not the oldest.
    close_any: bool,
    /// Where the trading day starts at midnight.
    timezone: Tz,
    claims: Vec<Claim>,
    /// Where on the bar's path the order now filling was reached.
    filling_at: f64,
    /// The chart timeframe the strategy runs on, for annualising its metrics.
    timeframe: Timeframe,
    /// Starting capital, kept so `strategy.netprofit` can be derived from the
    /// equity identity.
    initial: f64,
    /// Cash balance; commission is charged here, price P&L in `realized`.
    cash: f64,
    realized: f64,

    /// Pending orders keyed by id, so a resubmission replaces rather than
    /// stacks — matching Pine's order commands.
    pending: HashMap<String, Order>,
    /// Insertion order of `pending`, so fills happen in submission order.
    order: Vec<String>,
    /// Exit brackets, evaluated each bar after the pending orders.
    exits: Vec<Exit>,

    open: Vec<Trade>,
    closed: Vec<Trade>,
    stats: Stats,

    bar_index: u64,

    // Risk rules (`strategy.risk.*`), and the running state that enforces them.
    entry_filter: EntryFilter,
    max_position_size: Option<f64>,
    max_drawdown: Option<RiskType>,
    max_intraday_loss: Option<RiskType>,
    max_cons_loss_days: Option<u32>,
    max_intraday_filled_orders: Option<u32>,
    /// Highest equity seen over the whole run (for `max_drawdown`).
    peak_equity: f64,
    /// Close-equity extremes the reported drawdown/run-up measure against.
    /// Kept apart from `peak_equity`, which the risk rule updates before a
    /// flatten; these follow the settled equity after it.
    close_peak: f64,
    close_trough: f64,
    /// The current trading day: the date of `bar.time` in `timezone`.
    day: Option<i32>,
    /// Equity entering the current day (for the daily loss/win verdict).
    day_start_equity: f64,
    /// Highest equity seen so far today (for `max_intraday_loss`).
    intraday_peak: f64,
    /// The previous bar's close equity — the day's final value at a rollover.
    last_equity: f64,
    /// Orders filled so far today (for `max_intraday_filled_orders`).
    filled_today: u32,
    consecutive_loss_days: u32,
    /// Halted for the rest of the run (`max_drawdown`, `max_cons_loss_days`).
    halted: bool,
    /// The bar the run halted on, once a rest-of-run rule fired.
    halted_bar: Option<u64>,
    /// Halted for the rest of the day (`max_intraday_loss`).
    halted_today: bool,
}

impl<F: FillModel> BarBroker<F> {
    pub fn new(fills: F, initial_capital: f64) -> Self {
        Self {
            fills,
            commission: None,
            sizing: Sizing::Contracts(1.0),
            max_entries: 1,
            mintick: 0.0,
            orders_on_close: false,
            margin_long: None,
            margin_short: None,
            mincontract: 0.0,
            point: 1.0,
            close_any: false,
            timezone: Tz::UTC,
            claims: Vec::new(),
            filling_at: 0.0,
            timeframe: Timeframe::default(),
            initial: initial_capital,
            cash: initial_capital,
            realized: 0.0,
            pending: HashMap::new(),
            order: Vec::new(),
            exits: Vec::new(),
            open: Vec::new(),
            closed: Vec::new(),
            stats: Stats::default(),
            bar_index: 0,
            entry_filter: EntryFilter::All,
            max_position_size: None,
            max_drawdown: None,
            max_intraday_loss: None,
            max_cons_loss_days: None,
            max_intraday_filled_orders: None,
            peak_equity: initial_capital,
            close_peak: initial_capital,
            close_trough: initial_capital,
            day: None,
            day_start_equity: initial_capital,
            intraday_peak: initial_capital,
            last_equity: initial_capital,
            filled_today: 0,
            consecutive_loss_days: 0,
            halted: false,
            halted_bar: None,
            halted_today: false,
        }
    }

    pub fn with_commission(mut self, commission: Commission) -> Self {
        self.commission = Some(commission);
        self
    }

    pub fn with_sizing(mut self, sizing: Sizing) -> Self {
        self.sizing = sizing;
        self
    }

    pub fn with_mintick(mut self, mintick: f64) -> Self {
        self.mintick = mintick;
        self
    }

    pub fn with_pyramiding(mut self, pyramiding: usize) -> Self {
        self.max_entries = pyramiding.max(1);
        self
    }

    pub fn with_orders_on_close(mut self, on: bool) -> Self {
        self.orders_on_close = on;
        self
    }

    pub fn with_margin(mut self, long: Option<f64>, short: Option<f64>, mincontract: f64) -> Self {
        self.margin_long = long;
        self.margin_short = short;
        self.mincontract = mincontract;
        self
    }

    /// A `value` of 0 or less means unknown, and counts as 1.
    pub fn with_pointvalue(mut self, value: f64) -> Self {
        if value > 0.0 {
            self.point = value;
        }
        self
    }

    pub fn with_close_any(mut self, any: bool) -> Self {
        self.close_any = any;
        self
    }

    /// An IANA name; anything else leaves days in UTC.
    pub fn with_timezone(mut self, name: &str) -> Self {
        self.timezone = name.parse().unwrap_or(Tz::UTC);
        self
    }

    pub fn with_timeframe(mut self, timeframe: Timeframe) -> Self {
        self.timeframe = timeframe;
        self
    }

    fn open_lots_toward(&self, direction: Direction) -> usize {
        self.open
            .iter()
            .filter(|t| t.size.signum() == direction.sign())
            .count()
    }

    fn net_size(&self) -> f64 {
        self.open.iter().map(|t| t.size).sum()
    }

    /// Net signed size still open for entry `target` (the whole position if `None`).
    fn matched_size(&self, target: Option<&str>) -> f64 {
        self.claims
            .iter()
            .filter(|c| target.is_none_or(|id| c.id == id))
            .map(|c| c.size)
            .sum()
    }

    /// Average entry price of what `target` has open, weighted by size.
    fn matched_avg(&self, target: Option<&str>) -> f64 {
        let (value, qty): (f64, f64) = self
            .claims
            .iter()
            .filter(|c| target.is_none_or(|id| c.id == id))
            .fold((0.0, 0.0), |(v, q), c| (v + c.price * c.size, q + c.size));
        if qty == 0.0 {
            0.0
        } else {
            value / qty
        }
    }

    /// Take `qty` contracts off what `target` has open, oldest first.
    fn release(&mut self, mut qty: f64, target: Option<&str>) {
        for claim in &mut self.claims {
            if qty <= 0.0 {
                break;
            }
            if target.is_none_or(|id| claim.id == id) {
                let taken = qty.min(claim.size.abs());
                claim.size -= taken * claim.size.signum();
                qty -= taken;
            }
        }
        self.claims.retain(|c| c.size.abs() > 1e-9);
    }

    fn commission_on(&self, qty: f64, price: f64) -> f64 {
        self.commission
            .map_or(0.0, |c| c.charge(qty, price * self.point))
    }

    /// Apply a fill of `signed_qty` contracts at `price`: close opposing lots
    /// first (FIFO), then open a lot with whatever direction remains. `target`
    /// restricts which lots may be closed to those from that entry — a reducing
    /// order leaves the remainder unopened, so it only ever shrinks them.
    fn apply_fill(&mut self, mut signed_qty: f64, price: f64, id: &str, target: Option<&str>) {
        // This fill's commission, split across the portions it closes and opens
        // by contract count, so each closed trade carries its exit commission
        // and each opened lot its entry commission.
        let order_qty_abs = signed_qty.abs();
        let order_commission = self.commission_on(signed_qty, price);
        self.cash -= order_commission;

        // Close opposing open lots, oldest first. A partial close records a
        // closed trade for the exited portion and leaves the rest open, as Pine
        // does, so `strategy.closedtrades` counts partial exits too.
        let lots_of = target.filter(|_| self.close_any);
        let mut released = 0.0;
        while signed_qty != 0.0 {
            let Some(index) = self.open.iter().position(|t| {
                t.size.signum() != signed_qty.signum()
                    && lots_of.is_none_or(|want| t.entry_id == want)
            }) else {
                break;
            };

            let lot = &self.open[index];
            let closed = signed_qty.abs().min(lot.size.abs());
            let closed_signed = closed * lot.size.signum();
            let entry_share = lot.commission * closed / lot.size.abs();
            let exit_share = order_commission * closed / order_qty_abs;

            self.realized += (price - lot.entry_price) * closed_signed * self.point;
            released += closed;
            signed_qty += closed_signed; // moves signed_qty toward zero

            let trade = Trade {
                entry_id: lot.entry_id.clone(),
                size: closed_signed,
                entry_price: lot.entry_price,
                entry_bar: lot.entry_bar,
                exit_price: Some(price),
                exit_bar: Some(self.bar_index),
                commission: entry_share + exit_share,
                point_value: self.point,
            };
            self.stats.record_close(&trade);
            self.closed.push(trade);

            let lot = &mut self.open[index];
            lot.size -= closed_signed;
            lot.commission -= entry_share;
            if lot.size == 0.0 {
                self.open.remove(index);
            }
        }

        self.release(released, target);

        // Whatever quantity is left opens a new lot — but only for an entry. A
        // targeted reduce never flips into a new position, so it stops here.
        if signed_qty != 0.0 && target.is_none() {
            self.claims.push(Claim {
                id: id.to_string(),
                size: signed_qty,
                price,
                bar: self.bar_index,
                at: self.filling_at,
            });
            self.open.push(Trade {
                entry_id: id.to_string(),
                size: signed_qty,
                entry_price: price,
                entry_bar: self.bar_index,
                exit_price: None,
                exit_bar: None,
                commission: order_commission * signed_qty.abs() / order_qty_abs,
                point_value: self.point,
            });
        }
    }

    /// The signed quantity an order actually trades at `price`, resolving the
    /// default quantity and, for a reducing or reversing order, the position.
    fn resolve_qty(&self, order: &Order, price: f64) -> f64 {
        if order.reduce_only {
            // Never flips: close at most the matched position. An explicit qty
            // wins; otherwise `qty_percent` closes that share, and with neither
            // `strategy.close` shuts the whole position.
            let pool = self.matched_size(order.close_target.as_deref());
            let closable = match (order.qty, order.qty_percent) {
                (Some(q), _) => pool.abs().min(q.abs()),
                (None, Some(pct)) => pool.abs() * (pct / 100.0),
                (None, None) => pool.abs(),
            };
            return -pool.signum() * closable;
        }

        let requested = match order.qty {
            Some(q) => q.abs(),
            None => {
                // Pine sizes a default-qty order from the close of the bar it
                // was generated on; fall back to the fill price if unstamped.
                let sizing_price = order.sizing_price.unwrap_or(price);
                self.sizing
                    .contracts(sizing_price * self.point, self.equity(sizing_price))
            }
        };
        let requested = self.whole(requested);
        let net = self.net_size();
        let want = order.direction.sign() * requested;
        if order.reverses && net != 0.0 && net.signum() != order.direction.sign() {
            // Close the opposite position and open `requested` the other way.
            want - net
        } else {
            want
        }
    }

    /// `qty` cut to a multiple of the smallest order size.
    fn whole(&self, qty: f64) -> f64 {
        if self.mincontract > 0.0 {
            // The margin keeps 0.3 / 0.1 from losing a step.
            (qty / self.mincontract + 1e-9).floor() * self.mincontract
        } else {
            qty
        }
    }

    /// Whether the account could not carry the position `qty` would lead to,
    /// at the price the order was sized on. A gap between that and the fill is
    /// left to the margin calls.
    fn unaffordable(&self, order: &Order, qty: f64, price: f64) -> bool {
        let net = self.net_size();
        let after = net + qty;
        let grows = after.abs() > net.abs() || after * net < 0.0;
        let percent = if after > 0.0 {
            self.margin_long
        } else {
            self.margin_short
        };
        let Some(ratio) = percent.map(|p| p / 100.0).filter(|r| *r > 0.0) else {
            return false;
        };
        let price = order.sizing_price.unwrap_or(price);
        grows && after.abs() * price * self.point * ratio > self.equity(price) * (1.0 + 1e-9)
    }

    /// Fill the exit brackets this bar reaches, the one it reaches first first.
    fn evaluate_exits(&mut self, bar: &Bar) {
        loop {
            let first = self
                .exits
                .iter()
                .enumerate()
                .filter_map(|(i, exit)| {
                    let (at, price) = self.walk_exit(exit, bar)?.hit?;
                    Some((i, at, price))
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((index, _, price)) = first else {
                break;
            };
            let exit = self.exits.remove(index);
            let target = exit.from_entry.as_deref();
            let pos = self.matched_size(target);
            let requested = match (exit.qty, exit.qty_percent) {
                (Some(q), _) => pos.abs().min(q.abs()),
                (None, Some(pct)) => pos.abs() * (pct / 100.0),
                (None, None) => pos.abs(),
            };
            self.apply_fill(-pos.signum() * requested, price, &exit.id, target);
        }
        // Carry the trailing stops of what stays on to the next bar.
        let states: Vec<_> = self
            .exits
            .iter()
            .map(|exit| self.walk_exit(exit, bar))
            .collect();
        for (exit, walk) in self.exits.iter_mut().zip(states) {
            if let Some(walk) = walk {
                exit.activated = walk.activated;
                exit.peak = walk.peak;
            }
        }
    }

    /// Follow `bar`'s path for one exit, from where its entry filled. `None`
    /// while it has no position to protect.
    ///
    /// The stop-loss and the trailing stop fill on the way against the
    /// position, the take-profit on the way for it. The trailing stop is armed
    /// once price moves `trail_points` past the entry or touches `trail_price`,
    /// and stays `trail_offset` ticks behind the best price since.
    fn walk_exit(&self, exit: &Exit, bar: &Bar) -> Option<Walk> {
        let target = exit.from_entry.as_deref();
        let pos = self.matched_size(target);
        if pos == 0.0 {
            return None;
        }
        let dir = pos.signum();
        let entry = self.matched_avg(target);
        let mintick = self.mintick;
        let exit_dir = if dir > 0.0 {
            Direction::Short
        } else {
            Direction::Long
        };
        let target_price = exit
            .limit
            .or_else(|| exit.profit_ticks.map(|t| entry + dir * t * mintick));
        let stop_price = exit
            .stop
            .or_else(|| exit.loss_ticks.map(|t| entry - dir * t * mintick));
        let trail_from = exit
            .trail_price
            .or_else(|| exit.trail_points.map(|t| entry + dir * t * mintick));

        let since = self
            .claims
            .iter()
            .filter(|c| c.bar == self.bar_index && target.is_none_or(|id| c.id == id))
            .fold(0.0, |at, c| c.at.max(at));
        let path = path(bar);
        let start = price_at(&path, since);

        let mut walk = Walk {
            hit: None,
            activated: exit.activated,
            peak: exit.peak,
        };
        // The starting point first, which a gap may have carried past a level,
        // then each leg still ahead.
        let legs = (0..3).filter_map(|i| {
            let (begin, end) = (since.max(i as f64), (i + 1) as f64);
            (end > begin).then(|| (begin, price_at(&path, begin), end, path[i + 1]))
        });
        for (begin, from, end, to) in std::iter::once((since, start, since, start)).chain(legs) {
            let point = begin == end;
            let leg = Bar {
                open: from,
                high: from.max(to),
                low: from.min(to),
                close: to,
                ..bar.clone()
            };
            let at = |level: f64| {
                if from == to {
                    begin
                } else {
                    begin + ((level - from) / (to - from)).clamp(0.0, 1.0) * (end - begin)
                }
            };

            if point || (to - from) * dir < 0.0 {
                let trail = match (walk.activated, walk.peak, exit.trail_offset) {
                    (true, Some(peak), Some(offset)) => Some(peak - dir * offset * mintick),
                    _ => None,
                };
                // Of two stops, the one price comes to first.
                let stop = match (stop_price, trail) {
                    (Some(a), Some(b)) => Some(if dir > 0.0 { a.max(b) } else { a.min(b) }),
                    (a, b) => a.or(b),
                };
                walk.hit = stop.and_then(|level| {
                    let price = self.leg_fill(OrderKind::Stop(level), exit_dir, &leg)?;
                    Some((at(level), price))
                });
            }
            if walk.hit.is_none() && (point || (to - from) * dir > 0.0) {
                walk.hit = target_price.and_then(|level| {
                    let price = self.leg_fill(OrderKind::Limit(level), exit_dir, &leg)?;
                    Some((at(level), price))
                });
            }
            if walk.hit.is_some() {
                break;
            }

            if exit.trail_offset.is_some() {
                walk.activated |= trail_from.is_some_and(|level| (to - level) * dir >= 0.0);
                if walk.activated {
                    walk.peak = Some(match walk.peak {
                        Some(peak) if (peak - to) * dir > 0.0 => peak,
                        _ => to,
                    });
                }
            }
        }
        Some(walk)
    }

    /// The fill price of one exit leg against `bar`, or `None` if unreached.
    fn leg_fill(&self, kind: OrderKind, direction: Direction, bar: &Bar) -> Option<f64> {
        let leg = Order {
            kind,
            ..Order::market("", direction, None)
        };
        self.fills.fill(&leg, bar)
    }

    /// Whether an entry order is blocked by the pyramiding limit: it would add a
    /// new lot to an already-full stack on its own side.
    fn pyramiding_blocks(&self, order: &Order) -> bool {
        if order.reduce_only || !order.reverses {
            return false; // Only `strategy.entry` obeys pyramiding.
        }
        let net = self.net_size();
        let same_side = net != 0.0 && net.signum() == order.direction.sign();
        same_side && self.open_lots_toward(order.direction) >= self.max_entries
    }

    /// Apply an OCA group's effect after `filled` executes: cancel the group's
    /// other unfilled orders, or reduce them by the filled size.
    fn apply_oca(&mut self, filled: &Order, filled_qty: f64) {
        let Some(group) = filled.oca_name.clone() else {
            return;
        };
        if filled.oca_type == OcaType::None {
            return;
        }
        let siblings: Vec<String> = self
            .pending
            .values()
            .filter(|o| o.id != filled.id && o.oca_name.as_deref() == Some(group.as_str()))
            .map(|o| o.id.clone())
            .collect();
        for id in siblings {
            match filled.oca_type {
                OcaType::Cancel => {
                    self.pending.remove(&id);
                    self.order.retain(|o| o != &id);
                }
                OcaType::Reduce => {
                    if let Some(o) = self.pending.get_mut(&id) {
                        // Shrink by the filled size; a non-positive remainder
                        // cancels the order outright.
                        let base = o.qty.unwrap_or(filled_qty.abs());
                        let left = base - filled_qty.abs();
                        if left > 0.0 {
                            o.qty = Some(left);
                        } else {
                            self.pending.remove(&id);
                            self.order.retain(|o| o != &id);
                        }
                    }
                }
                OcaType::None => {}
            }
        }
    }

    /// Whether a risk rule rejects `order` outright at submission. Exits and
    /// reduce-only orders always pass — a rule may stop new exposure but never
    /// traps an open position.
    fn risk_rejects(&self, order: &Order) -> bool {
        if order.reduce_only {
            return false;
        }
        if self.halted || self.halted_today {
            return true;
        }
        !self.entry_filter.allows(order.direction)
        // The daily fill cap is enforced per fill in `advance`, not here — an
        // order under the cap at submission may still be over it by the time it
        // fills.
    }

    /// Halt the strategy for the rest of the run, recording the bar it happened
    /// on (a rest-of-run risk rule fired).
    fn halt(&mut self) {
        self.halted = true;
        self.halted_bar = Some(self.bar_index);
    }

    /// Roll intraday state when `time` lands on a new day in the symbol's
    /// timezone, and settle the day that just ended for `max_cons_loss_days`.
    fn roll_day(&mut self, time: i64) {
        // Midnight, not the session's open: right for stocks, extended hours
        // included. A futures session that starts the evening before is split.
        let bucket = DateTime::from_timestamp_millis(time)
            .map_or(0, |at| at.with_timezone(&self.timezone).num_days_from_ce());
        match self.day {
            Some(current) if current == bucket => return,
            Some(_) => {
                // The day just ended: a losing day advances the streak, a
                // non-losing one resets it.
                if let Some(limit) = self.max_cons_loss_days {
                    if self.last_equity < self.day_start_equity {
                        self.consecutive_loss_days += 1;
                        if self.consecutive_loss_days >= limit {
                            self.halt();
                        }
                    } else {
                        self.consecutive_loss_days = 0;
                    }
                }
            }
            None => {}
        }
        // Start the new day from the equity carried across the boundary.
        self.day = Some(bucket);
        self.day_start_equity = self.last_equity;
        self.intraday_peak = self.last_equity;
        self.filled_today = 0;
        self.halted_today = false;
    }

    /// Reduce an entry `qty` so the resulting position stays within
    /// `max_position_size`; returns 0 when even the smallest step would exceed it
    /// (Pine then places nothing).
    fn clamp_to_max_position(&self, order: &Order, qty: f64) -> f64 {
        let Some(max) = self.max_position_size else {
            return qty;
        };
        if order.reduce_only {
            return qty;
        }
        let after = self.position().size + qty;
        if after.abs() <= max {
            return qty;
        }
        // Allow only up to `max` in the resulting direction; if that flips the
        // order's sign, the position is already at the cap — place nothing.
        let clamped = max * after.signum() - self.position().size;
        if clamped == 0.0 || clamped.signum() != qty.signum() {
            0.0
        } else {
            clamped
        }
    }

    /// Close the whole position at `price` — the forced exit a breached drawdown
    /// or intraday-loss rule performs.
    fn flatten(&mut self, price: f64) {
        let size = self.position().size;
        if size != 0.0 {
            self.apply_fill(-size, price, "risk_flatten", None);
        }
    }

    /// Sell (or buy back) part of a position whose margin the account no longer
    /// covers at the bar's worst price. The quantity follows TradingView's
    /// published steps: the shortfall over the margin ratio, in contracts, cut to
    /// the smallest order size, times four.
    fn check_margin(&mut self, bar: &Bar) {
        let size = self.net_size();
        let (percent, price) = if size > 0.0 {
            // A fully funded long cannot be called.
            (self.margin_long.filter(|p| *p < 100.0), bar.low)
        } else {
            (self.margin_short, bar.high)
        };
        let Some(ratio) = percent.map(|p| p / 100.0).filter(|r| *r > 0.0) else {
            return;
        };
        if size == 0.0 || price <= 0.0 {
            return;
        }
        let value = price * self.point;
        let shortfall = size.abs() * value * ratio - self.equity(price);
        if shortfall <= 0.0 {
            return;
        }
        let cover = self.whole(shortfall / ratio / value);
        let quantity = (cover * 4.0).min(size.abs());
        if quantity > 0.0 {
            self.apply_fill(-size.signum() * quantity, price, "Margin call", None);
            self.stats.margin_calls += 1;
        }
    }

    /// Mark equity at the bar's close, update the peaks, and enforce the
    /// equity-drop rules — cancelling and flattening on a breach.
    fn mark_and_check_risk(&mut self, bar: &Bar) {
        let equity = self.equity(bar.close);
        self.peak_equity = self.peak_equity.max(equity);
        self.intraday_peak = self.intraday_peak.max(equity);

        // Drawdown is measured to the bar's adverse intrabar extreme (equity
        // marked at the high and the low), so the rule agrees with the reported
        // `strategy.max_drawdown`. The peak still tracks close equity, so an
        // intrabar swing does not move the mark.
        let intrabar_low = self.equity(bar.high).min(self.equity(bar.low));

        if let Some(rule) = self.max_drawdown {
            if !self.halted && self.peak_equity - intrabar_low >= rule.threshold(self.peak_equity) {
                self.cancel_all();
                self.flatten(bar.close);
                self.halt();
            }
        }
        if let Some(rule) = self.max_intraday_loss {
            if !self.halted_today
                && self.intraday_peak - intrabar_low >= rule.threshold(self.intraday_peak)
            {
                self.cancel_all();
                self.flatten(bar.close);
                self.halted_today = true;
            }
        }

        // Recompute after a possible flatten, so the day P&L and next mark start
        // from the settled equity.
        self.last_equity = self.equity(bar.close);
    }

    /// Update the reported equity extremes and position maxima from the
    /// settled state at the bar's close. The peak/trough track close equity,
    /// so an intrabar swing measures against them without moving them.
    fn mark_stats(&mut self, bar: &Bar) {
        let equity = self.equity(bar.close);
        self.close_peak = self.close_peak.max(equity);
        self.close_trough = self.close_trough.min(equity);
        let (hi, lo) = (self.equity(bar.high), self.equity(bar.low));
        let (intrabar_low, intrabar_high) = (hi.min(lo), hi.max(lo));
        let size = self.position().size;

        let stats = &mut self.stats;
        stats.max_drawdown = stats.max_drawdown.max(self.close_peak - intrabar_low);
        stats.max_runup = stats.max_runup.max(intrabar_high - self.close_trough);
        if self.close_peak > 0.0 {
            let dd = (self.close_peak - intrabar_low) / self.close_peak * 100.0;
            stats.max_drawdown_percent = stats.max_drawdown_percent.max(dd);
        }
        if self.close_trough > 0.0 {
            let ru = (intrabar_high - self.close_trough) / self.close_trough * 100.0;
            stats.max_runup_percent = stats.max_runup_percent.max(ru);
        }
        stats.max_contracts_all = stats.max_contracts_all.max(size.abs());
        if size > 0.0 {
            stats.max_contracts_long = stats.max_contracts_long.max(size);
        } else if size < 0.0 {
            stats.max_contracts_short = stats.max_contracts_short.max(-size);
        }
    }

    /// Fill the pending orders `takes` accepts, in submission order; a filled
    /// order leaves the book.
    fn fill_pending(&mut self, bar: &Bar, takes: impl Fn(&Order) -> bool) {
        // In the order the bar's path reaches them; those at the same point
        // keep the order they were submitted in.
        let mut ids: Vec<(f64, String)> = self
            .order
            .iter()
            .filter_map(|id| Some((reach_of(self.pending.get(id)?, bar), id.clone())))
            .collect();
        ids.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (reached, id) in ids {
            let Some(order) = self.pending.get(&id).cloned() else {
                continue;
            };
            if !takes(&order) {
                continue;
            }
            // While halted (for the run or the day), drop new entries; a
            // reduce-only exit still fills so an open position can be closed.
            if (self.halted || self.halted_today) && !order.reduce_only {
                self.pending.remove(&id);
                self.order.retain(|o| o != &id);
                continue;
            }
            if self.pyramiding_blocks(&order) {
                // The stack is full: drop the entry, as Pine rejects it.
                self.pending.remove(&id);
                self.order.retain(|o| o != &id);
                continue;
            }
            // Once the day's fill cap is reached, no more orders fill — except a
            // reduce-only exit of the current position. Enforced here, per fill,
            // so orders already pending when the bar opens are capped too.
            if !order.reduce_only {
                if let Some(cap) = self.max_intraday_filled_orders {
                    if self.filled_today >= cap {
                        self.pending.remove(&id);
                        self.order.retain(|o| o != &id);
                        continue;
                    }
                }
            }
            let mut order = order;
            if order.reduce_only {
                // A closing order is submitted without a side: it trades against
                // the position, which is also the side its slippage hurts.
                order.direction = if self.matched_size(order.close_target.as_deref()) > 0.0 {
                    Direction::Short
                } else {
                    Direction::Long
                };
            }
            if let Some(price) = self.fills.fill(&order, bar) {
                let qty = self.clamp_to_max_position(&order, self.resolve_qty(&order, price));
                if qty != 0.0 && (order.reduce_only || !self.unaffordable(&order, qty, price)) {
                    self.filling_at = if reached.is_finite() { reached } else { 0.0 };
                    self.apply_fill(qty, price, &order.id, order.close_target.as_deref());
                    self.filling_at = 0.0;
                    self.apply_oca(&order, qty);
                    self.filled_today += 1;
                }
                self.pending.remove(&id);
                self.order.retain(|o| o != &id);
            }
        }
    }
}

impl<F: FillModel> Broker for BarBroker<F> {
    fn submit(&mut self, order: Order) {
        if self.risk_rejects(&order) {
            return;
        }
        if !self.pending.contains_key(&order.id) {
            self.order.push(order.id.clone());
        }
        self.pending.insert(order.id.clone(), order);
    }

    fn set_risk(&mut self, rule: RiskRule) {
        match rule {
            RiskRule::AllowEntryIn(filter) => self.entry_filter = filter,
            RiskRule::MaxPositionSize(size) => self.max_position_size = Some(size.abs()),
            RiskRule::MaxDrawdown(threshold) => self.max_drawdown = Some(threshold),
            RiskRule::MaxIntradayLoss(threshold) => self.max_intraday_loss = Some(threshold),
            RiskRule::MaxConsLossDays(days) => self.max_cons_loss_days = Some(days),
            RiskRule::MaxIntradayFilledOrders(count) => {
                self.max_intraday_filled_orders = Some(count)
            }
        }
    }

    fn submit_exit(&mut self, mut exit: Exit) {
        if let Some(slot) = self.exits.iter_mut().find(|e| e.id == exit.id) {
            // Re-submitting the same exit each bar must not restart a trailing
            // stop, so carry its runtime state onto the replacement.
            exit.activated = slot.activated;
            exit.peak = slot.peak;
            *slot = exit;
        } else {
            self.exits.push(exit);
        }
    }

    fn cancel(&mut self, id: &str) {
        if self.pending.remove(id).is_some() {
            self.order.retain(|o| o != id);
        }
        self.exits.retain(|e| e.id != id);
    }

    fn cancel_all(&mut self) {
        self.pending.clear();
        self.order.clear();
        self.exits.clear();
    }

    fn advance(&mut self, bar: &Bar) {
        self.bar_index = bar.index;
        self.roll_day(bar.time);

        self.fill_pending(bar, |_| true);
        // Then the protective exits, against the position those fills produced,
        // and the margin of what is left.
        self.evaluate_exits(bar);
        self.check_margin(bar);

        // Finally settle equity for the bar and enforce the equity-drop rules,
        // then take the reported figures from what settled.
        self.mark_and_check_risk(bar);
        self.mark_stats(bar);
    }

    fn position(&self) -> Position {
        let size = self.net_size();
        if size == 0.0 {
            return Position::default();
        }
        // Average price weighted over the open lots on the net side.
        let (value, qty): (f64, f64) = self
            .open
            .iter()
            .filter(|t| t.size.signum() == size.signum())
            .fold((0.0, 0.0), |(v, q), t| {
                (v + t.entry_price * t.size, q + t.size)
            });
        Position {
            size,
            avg_price: if qty == 0.0 { 0.0 } else { value / qty },
        }
    }

    fn initial_capital(&self) -> f64 {
        self.initial
    }

    fn equity(&self, price: f64) -> f64 {
        let unrealized: f64 = self
            .open
            .iter()
            .map(|t| (price - t.entry_price) * t.size * self.point)
            .sum();
        self.cash + self.realized + unrealized
    }

    fn open_trades(&self) -> Vec<&Trade> {
        self.open.iter().collect()
    }

    fn closed_trades(&self) -> &[Trade] {
        &self.closed
    }

    fn stats(&self) -> &Stats {
        &self.stats
    }

    fn timeframe(&self) -> Timeframe {
        self.timeframe.clone()
    }

    fn halted_bar(&self) -> Option<u64> {
        self.halted_bar
    }

    fn post_hook(&mut self, bar: &Bar) {
        let on_close = self.orders_on_close;
        if on_close || self.pending.values().any(|o| o.at_close) {
            // One more tick, at the closing price.
            let close = Bar {
                open: bar.close,
                high: bar.close,
                low: bar.close,
                ..bar.clone()
            };
            self.fill_pending(&close, |o| on_close || o.at_close);
            if on_close {
                self.evaluate_exits(&close);
            }
            self.mark_and_check_risk(&close);
            self.mark_stats(&close);
        }
        let equity = self.equity(bar.close);
        self.stats.equity.push(equity);
        self.stats.mark_price = bar.close;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Commission, Direction, OrderKind, PineFills};

    fn bar(index: u64, open: f64, high: f64, low: f64, close: f64) -> Bar {
        Bar {
            open,
            high,
            low,
            close,
            volume: 0.0,
            index,
            ..Bar::default()
        }
    }

    fn broker() -> BarBroker<PineFills> {
        BarBroker::new(PineFills::default(), 10_000.0)
    }

    /// A bar carrying a `time`, so day-boundary rules can be exercised.
    fn bar_at(index: u64, time: i64, open: f64, high: f64, low: f64, close: f64) -> Bar {
        Bar {
            time,
            ..bar(index, open, high, low, close)
        }
    }

    const DAY: i64 = 86_400_000;

    #[test]
    fn allow_entry_in_blocks_the_disallowed_direction() {
        let mut b = broker();
        b.set_risk(RiskRule::AllowEntryIn(EntryFilter::LongOnly));
        b.submit(Order::market("s", Direction::Short, Some(1.0))); // rejected
        b.submit(Order::market("l", Direction::Long, Some(1.0))); // allowed
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 1.0);
    }

    #[test]
    fn max_position_size_caps_the_entry() {
        let mut b = broker();
        b.set_risk(RiskRule::MaxPositionSize(3.0));
        b.submit(Order::market("l", Direction::Long, Some(10.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 3.0);
    }

    #[test]
    fn max_drawdown_flattens_and_halts() {
        let mut b = broker();
        b.set_risk(RiskRule::MaxDrawdown(RiskType::Cash(500.0)));
        b.submit(Order::market("l", Direction::Long, Some(100.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0)); // equity 10_000 (peak)
        b.advance(&bar(1, 100.0, 100.0, 90.0, 90.0)); // −1_000 > 500 → flatten + halt
        assert!(b.position().is_flat());
        assert_eq!(b.halted_bar(), Some(1));

        // A new entry after the halt is rejected for the rest of the run.
        b.submit(Order::market("l2", Direction::Long, Some(1.0)));
        b.advance(&bar(2, 90.0, 90.0, 90.0, 90.0));
        assert!(b.position().is_flat());
    }

    #[test]
    fn max_drawdown_measures_the_intrabar_low() {
        let mut b = broker();
        b.set_risk(RiskRule::MaxDrawdown(RiskType::Cash(500.0)));
        b.submit(Order::market("l", Direction::Long, Some(100.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0)); // long 100 @ 100, peak 10_000

        // The close recovers to 96 (−400, within the cap) but the low hit 90
        // (−1_000): the intrabar drawdown trips the rule the close alone would not.
        b.advance(&bar(1, 100.0, 100.0, 90.0, 96.0));
        assert!(b.position().is_flat());
    }

    #[test]
    fn max_intraday_filled_orders_resets_next_day() {
        let mut b = broker();
        b.set_risk(RiskRule::MaxIntradayFilledOrders(1));

        b.submit(Order::market("a", Direction::Long, Some(1.0)));
        b.advance(&bar_at(0, 0, 100.0, 100.0, 100.0, 100.0)); // fills → 1/1
                                                              // A second order the same day is blocked by the cap (a reversal, so
                                                              // pyramiding is not what stops it).
        b.submit(Order::market("b", Direction::Short, Some(2.0)));
        b.advance(&bar_at(1, 1_000, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 1.0);

        // The next day resets the count, so a fresh order fills.
        b.advance(&bar_at(2, DAY, 100.0, 100.0, 100.0, 100.0));
        b.submit(Order::market("c", Direction::Short, Some(1.0)));
        b.advance(&bar_at(3, DAY + 1_000, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, -1.0);
    }

    #[test]
    fn max_intraday_filled_orders_caps_already_pending_orders() {
        let mut b = broker();
        b.set_risk(RiskRule::MaxIntradayFilledOrders(1));

        // Both are under the cap at submission and both are pending when the bar
        // opens; only one may fill, since the cap is enforced per fill.
        b.submit(Order::market("a", Direction::Long, Some(1.0)));
        b.submit(Order::market("b", Direction::Short, Some(3.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));

        // "a" filled (long 1); "b" was blocked, not reversing the position.
        assert_eq!(b.position().size, 1.0);
    }

    #[test]
    fn max_cons_loss_days_halts_after_two_losing_days() {
        let mut b = broker();
        b.set_risk(RiskRule::MaxConsLossDays(2));

        // A long carried across three down-closing days.
        b.submit(Order::market("l", Direction::Long, Some(10.0)));
        b.advance(&bar_at(0, 0, 100.0, 100.0, 100.0, 99.0)); // day 0 ends at a loss
        b.advance(&bar_at(1, DAY, 99.0, 99.0, 98.0, 98.0)); // rolls day 0 → streak 1
        b.advance(&bar_at(2, 2 * DAY, 98.0, 98.0, 97.0, 97.0)); // rolls day 1 → streak 2 → halt

        // Halted: a reversing entry is rejected, so the position is unchanged.
        b.submit(Order::market("rev", Direction::Short, Some(20.0)));
        b.advance(&bar_at(3, 2 * DAY + 1_000, 97.0, 97.0, 97.0, 97.0));
        assert_eq!(b.position().size, 10.0);
    }

    #[test]
    fn a_market_entry_fills_at_the_open() {
        let mut b = broker();
        b.submit(Order::market("long", Direction::Long, Some(2.0)));
        b.advance(&bar(0, 100.0, 105.0, 99.0, 104.0));

        let pos = b.position();
        assert_eq!(pos.size, 2.0);
        assert_eq!(pos.avg_price, 100.0);
        // Marked at 104: two contracts up 4 each.
        assert_eq!(b.equity(104.0), 10_008.0);
    }

    #[test]
    fn a_closed_trade_keeps_its_size_and_profit() {
        let mut b = broker();
        b.submit(Order::market("L", Direction::Long, Some(2.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        b.submit(Order {
            reduce_only: true,
            ..Order::market("L", Direction::Short, None)
        });
        b.advance(&bar(1, 110.0, 110.0, 110.0, 110.0));

        let trade = &b.closed_trades()[0];
        assert_eq!(trade.size, 2.0);
        assert_eq!(trade.entry_price, 100.0);
        assert_eq!(trade.exit_price, Some(110.0));
        assert_eq!(trade.profit(0.0), 20.0); // (110 - 100) * 2, price ignored once closed
    }

    #[test]
    fn closing_realises_profit_and_flattens() {
        let mut b = broker();
        b.submit(Order::market("long", Direction::Long, Some(1.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));

        b.submit(Order {
            reduce_only: true,
            ..Order::market("exit", Direction::Short, Some(1.0))
        });
        b.advance(&bar(1, 110.0, 110.0, 110.0, 110.0));

        assert!(b.position().is_flat());
        assert_eq!(b.closed_trades().len(), 1);
        assert_eq!(b.equity(110.0), 10_010.0);
    }

    #[test]
    fn an_opposite_entry_reverses_the_position() {
        let mut b = broker();
        b.submit(Order::market("a", Direction::Long, Some(5.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));

        // Short 5 against long 5 sells 10: closes the long and opens short 5.
        b.submit(Order::market("b", Direction::Short, Some(5.0)));
        b.advance(&bar(1, 100.0, 100.0, 100.0, 100.0));

        assert_eq!(b.position().size, -5.0);
        assert_eq!(b.closed_trades().len(), 1);
    }

    #[test]
    fn a_buy_limit_waits_for_the_price() {
        let mut b = broker();
        b.submit(Order {
            kind: OrderKind::Limit(95.0),
            reverses: false,
            ..Order::market("buy", Direction::Long, Some(1.0))
        });

        // Bar stays above 95: no fill.
        b.advance(&bar(0, 100.0, 101.0, 96.0, 99.0));
        assert!(b.position().is_flat());

        // Next bar dips to 94: fills at the limit.
        b.advance(&bar(1, 97.0, 98.0, 94.0, 96.0));
        assert_eq!(b.position().size, 1.0);
        assert_eq!(b.position().avg_price, 95.0);
    }

    #[test]
    fn commission_reduces_equity() {
        let mut b = broker().with_commission(Commission::Percent(1.0));
        b.submit(Order::market("long", Direction::Long, Some(1.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));

        // 1% of 100 = 1.0 charged on entry.
        assert_eq!(b.equity(100.0), 9_999.0);
    }

    #[test]
    fn a_take_profit_exit_closes_when_price_reaches_it() {
        let mut b = broker();
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        b.submit_exit(Exit {
            limit: Some(110.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });

        // Entry fills at 100; this bar's high 105 does not reach 110.
        b.advance(&bar(0, 100.0, 105.0, 99.0, 104.0));
        assert_eq!(b.position().size, 1.0);

        // Next bar reaches 110: the take-profit sells at 110.
        b.advance(&bar(1, 106.0, 112.0, 105.0, 108.0));
        assert!(b.position().is_flat());
        assert_eq!(b.closed_trades().len(), 1);
        assert_eq!(b.equity(108.0), 10_010.0); // realised +10
    }

    #[test]
    fn a_stop_loss_in_ticks_sits_a_distance_from_the_entry() {
        // mintick 0.5, loss 4 ticks -> stop 2.0 below a long entry.
        let fills = PineFills {
            mintick: 0.5,
            ..PineFills::default()
        };
        let mut b = BarBroker::new(fills, 10_000.0).with_mintick(0.5);
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        b.submit_exit(Exit {
            loss_ticks: Some(4.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });

        // Entry fills at 100; stop is 98. This bar's low 99 stays above it.
        b.advance(&bar(0, 100.0, 105.0, 99.0, 104.0));
        assert_eq!(b.position().size, 1.0);

        // Next bar dips to 97: the stop sells at 98.
        b.advance(&bar(1, 100.0, 101.0, 97.0, 99.0));
        assert!(b.position().is_flat());
        assert_eq!(b.equity(99.0), 9_998.0); // realised -2
    }

    #[test]
    fn close_targets_only_the_named_entry() {
        let mut b = broker();
        b.submit(Order {
            reverses: false,
            ..Order::market("A", Direction::Long, Some(1.0))
        });
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        b.submit(Order {
            reverses: false,
            ..Order::market("B", Direction::Long, Some(1.0))
        });
        b.advance(&bar(1, 101.0, 101.0, 101.0, 101.0));
        assert_eq!(b.position().size, 2.0);

        // Close only A: its lot goes, B's remains.
        b.submit(Order {
            reduce_only: true,
            close_target: Some("A".into()),
            qty: None,
            ..Order::market("A", Direction::Long, None)
        });
        b.advance(&bar(2, 102.0, 102.0, 102.0, 102.0));
        assert_eq!(b.position().size, 1.0);
        assert_eq!(b.closed_trades().len(), 1);
        assert_eq!(b.position().avg_price, 101.0); // B's entry
    }

    #[test]
    fn cash_sizing_buys_contracts_worth_the_cash() {
        let mut b = broker().with_sizing(Sizing::Cash(1_000.0));
        // No explicit qty: 1000 cash / 100 price = 10 contracts.
        b.submit(Order::market("L", Direction::Long, None));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 10.0);
    }

    #[test]
    fn percent_of_equity_sizing_scales_with_the_account() {
        let mut b = broker().with_sizing(Sizing::PercentOfEquity(50.0));
        // 50% of 10000 equity = 5000, at price 100 = 50 contracts.
        b.submit(Order::market("L", Direction::Long, None));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 50.0);
    }

    #[test]
    fn pyramiding_caps_entries_in_one_direction() {
        let mut b = broker().with_pyramiding(2);
        for (i, id) in ["A", "B", "C"].iter().enumerate() {
            b.submit(Order {
                reverses: true,
                ..Order::market(*id, Direction::Long, Some(1.0))
            });
            b.advance(&bar(i as u64, 100.0, 100.0, 100.0, 100.0));
        }
        // Two lots allowed; the third entry is rejected.
        assert_eq!(b.position().size, 2.0);
    }

    #[test]
    fn oca_cancel_removes_the_sibling_when_one_fills() {
        let mut b = broker();
        // A buy stop at 105 and a buy limit at 95, same OCA group.
        b.submit(Order {
            kind: OrderKind::Stop(105.0),
            oca_name: Some("G".into()),
            oca_type: OcaType::Cancel,
            ..Order::market("up", Direction::Long, Some(1.0))
        });
        b.submit(Order {
            kind: OrderKind::Limit(95.0),
            oca_name: Some("G".into()),
            oca_type: OcaType::Cancel,
            ..Order::market("down", Direction::Long, Some(1.0))
        });

        // This bar reaches both 105 and 95; the first to fill cancels the other.
        b.advance(&bar(0, 100.0, 106.0, 94.0, 100.0));
        assert_eq!(b.position().size, 1.0);
    }

    #[test]
    fn close_qty_percent_reduces_the_position() {
        let mut b = broker();
        b.submit(Order::market("L", Direction::Long, Some(4.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));

        // Close 50% of the 4-contract position: 2 remain.
        b.submit(Order {
            reduce_only: true,
            close_target: Some("L".into()),
            qty_percent: Some(50.0),
            qty: None,
            ..Order::market("L", Direction::Long, None)
        });
        b.advance(&bar(1, 110.0, 110.0, 110.0, 110.0));
        assert_eq!(b.position().size, 2.0);

        // The exited half is a closed trade; the rest stays open.
        assert_eq!(b.closed_trades().len(), 1);
        assert_eq!(b.closed_trades()[0].size, 2.0);
        assert_eq!(b.closed_trades()[0].profit(0.0), 20.0); // (110 - 100) * 2
        assert_eq!(b.open_trades().len(), 1);
        assert_eq!(b.open_trades()[0].size, 2.0);
    }

    #[test]
    fn a_trailing_stop_follows_the_peak_and_fills_at_its_level() {
        // mintick 0.5: activation 4 ticks (2.0) above entry, trailing 2 ticks
        // (1.0) behind the peak.
        let fills = PineFills {
            mintick: 0.5,
            ..PineFills::default()
        };
        let mut b = BarBroker::new(fills, 10_000.0).with_mintick(0.5);
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        b.submit_exit(Exit {
            trail_points: Some(4.0),
            trail_offset: Some(2.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });

        // Entry at 100; high 101 has not reached the 102 activation level.
        b.advance(&bar(0, 100.0, 101.0, 99.0, 100.0));
        assert_eq!(b.position().size, 1.0);

        // Same bar arms and fills: from the open price rallies to 105 (peak, so
        // the stop is at 104), then retraces to 101 — the stop fills at its own
        // level, for a profit of 4.
        b.advance(&bar(1, 104.0, 105.0, 101.0, 104.0));
        assert!(b.position().is_flat());
        assert_eq!(b.closed_trades().len(), 1);
        assert_eq!(b.equity(104.0), 10_004.0);
    }

    /// Two ticks of 0.5 against the order.
    fn slipping() -> BarBroker<PineFills> {
        let fills = PineFills {
            slippage: 2.0,
            mintick: 0.5,
            ..PineFills::default()
        };
        BarBroker::new(fills, 10_000.0).with_mintick(0.5)
    }

    fn close(id: &str) -> Order {
        Order {
            reduce_only: true,
            reverses: false,
            close_target: Some(id.into()),
            ..Order::market(id, Direction::Long, None)
        }
    }

    #[test]
    fn slippage_costs_on_both_sides_of_a_trade() {
        for (side, entry, exit) in [
            (Direction::Long, 101.0, 99.0),
            (Direction::Short, 99.0, 101.0),
        ] {
            let mut b = slipping();
            b.submit(Order::market("E", side, Some(1.0)));
            b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
            b.submit(close("E"));
            b.advance(&bar(1, 100.0, 100.0, 100.0, 100.0));
            let trade = &b.closed_trades()[0];
            assert_eq!((trade.entry_price, trade.exit_price), (entry, Some(exit)));
            assert_eq!(b.equity(100.0), 9_998.0);
        }
    }

    #[test]
    fn slippage_spares_limits_and_charges_trailing_stops() {
        let mut b = slipping();
        b.submit(Order {
            kind: OrderKind::Limit(98.0),
            ..Order::market("L", Direction::Long, Some(1.0))
        });
        b.advance(&bar(0, 100.0, 101.0, 97.0, 100.0));
        assert_eq!(b.position().avg_price, 98.0);

        // Armed at 100, the trail follows the high of 110 one point behind.
        b.submit_exit(Exit {
            trail_points: Some(4.0),
            trail_offset: Some(2.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });
        b.advance(&bar(1, 100.0, 110.0, 100.0, 105.0));
        assert_eq!(b.closed_trades()[0].exit_price, Some(108.0)); // 109 - 1
    }

    #[test]
    fn a_limit_can_need_price_to_move_past_it() {
        let fills = PineFills {
            mintick: 0.5,
            limit_verify_ticks: 2.0,
            ..PineFills::default()
        };
        let mut b = BarBroker::new(fills, 10_000.0);
        b.submit(Order {
            kind: OrderKind::Limit(98.0),
            ..Order::market("L", Direction::Long, Some(1.0))
        });
        b.advance(&bar(0, 100.0, 101.0, 97.5, 100.0));
        assert!(b.position().is_flat());
        b.advance(&bar(1, 100.0, 101.0, 97.0, 100.0));
        assert_eq!(b.position().avg_price, 98.0);
    }

    #[test]
    fn a_margin_call_sells_four_times_the_shortfall() {
        // 200 contracts at 100 on 10,000 of equity: 50% margin, fully used.
        let mut b = broker().with_margin(Some(50.0), None, 1.0);
        b.submit(Order::market("L", Direction::Long, Some(200.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.stats().margin_calls, 0);

        // At 98: equity 9,600, margin 9,800, short by 200. 200 / 0.5 / 98 is 4.08
        // contracts, so 4, times four.
        b.advance(&bar(1, 100.0, 100.0, 98.0, 99.0));
        assert_eq!(b.stats().margin_calls, 1);
        assert_eq!(b.position().size, 184.0);
        assert_eq!(b.closed_trades()[0].exit_price, Some(98.0));
    }

    #[test]
    fn a_fully_funded_long_gets_no_margin_call_and_a_short_can() {
        let mut long = broker().with_margin(Some(100.0), Some(100.0), 1.0);
        long.submit(Order::market("L", Direction::Long, Some(100.0)));
        long.advance(&bar(0, 100.0, 100.0, 50.0, 60.0));
        assert_eq!(long.stats().margin_calls, 0);

        let mut short = broker().with_margin(Some(100.0), Some(100.0), 1.0);
        short.submit(Order::market("S", Direction::Short, Some(100.0)));
        // At 110: equity 9,000, margin 11,000. 2,000 / 110 is 18.18, so 18 x 4.
        short.advance(&bar(0, 100.0, 110.0, 100.0, 105.0));
        assert_eq!(short.stats().margin_calls, 1);
        assert_eq!(short.position().size, -28.0);
    }

    #[test]
    fn orders_on_close_fill_on_the_bar_that_submits_them() {
        let mut b = broker().with_orders_on_close(true);
        let first = bar(0, 100.0, 106.0, 99.0, 105.0);
        b.advance(&first);
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        b.post_hook(&first);
        let trade = b.open_trades()[0];
        assert_eq!((trade.entry_price, trade.entry_bar), (105.0, 0));
    }

    #[test]
    fn an_immediate_close_leaves_other_orders_for_the_next_bar() {
        let mut b = broker();
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        let first = bar(0, 100.0, 106.0, 99.0, 105.0);
        b.advance(&first);
        b.submit(Order {
            at_close: true,
            ..close("L")
        });
        b.submit(Order::market("S", Direction::Short, Some(1.0)));
        b.post_hook(&first);
        assert!(b.position().is_flat());
        assert_eq!(b.closed_trades()[0].exit_price, Some(105.0));
        assert_eq!(b.backtest().equity, vec![10_005.0]);
        b.advance(&bar(1, 104.0, 104.0, 104.0, 104.0));
        assert_eq!(b.position().avg_price, 104.0);
    }

    fn pyramid_of_two(b: &mut BarBroker<PineFills>) {
        for (i, (id, price)) in [("A", 100.0), ("B", 110.0)].iter().enumerate() {
            b.submit(Order::market(*id, Direction::Long, Some(1.0)));
            b.advance(&bar(i as u64, *price, *price, *price, *price));
        }
    }

    #[test]
    fn closing_an_entry_takes_the_oldest_lot_unless_the_rule_is_any() {
        for (any, sold_from, left) in [(false, "A", "B"), (true, "B", "A")] {
            let mut b = broker().with_pyramiding(2).with_close_any(any);
            pyramid_of_two(&mut b);
            b.submit(close("B"));
            b.advance(&bar(2, 120.0, 120.0, 120.0, 120.0));
            assert_eq!(b.closed_trades()[0].entry_id, sold_from);
            assert_eq!(b.open_trades()[0].entry_id, left);

            // B has nothing left to close, whichever lot went; A still has.
            b.submit(close("B"));
            b.advance(&bar(3, 120.0, 120.0, 120.0, 120.0));
            assert_eq!(b.position().size, 1.0);
            b.submit(close("A"));
            b.advance(&bar(4, 120.0, 120.0, 120.0, 120.0));
            assert!(b.position().is_flat());
        }
    }

    #[test]
    fn a_tick_stop_is_measured_from_its_own_entry_under_fifo() {
        let mut b = broker().with_pyramiding(2).with_mintick(1.0);
        pyramid_of_two(&mut b);
        b.submit_exit(Exit {
            loss_ticks: Some(5.0),
            ..Exit::resting("X", Some("B".into()), None, None)
        });
        // 5 below B's 110, not below A's 100.
        b.advance(&bar(2, 108.0, 108.0, 104.0, 104.0));
        assert_eq!(b.closed_trades()[0].exit_price, Some(105.0));
        assert_eq!(b.closed_trades()[0].entry_id, "A");
    }

    #[test]
    fn entries_are_cut_to_the_smallest_order_size() {
        let mut b = broker()
            .with_sizing(Sizing::Cash(1_000.0))
            .with_margin(None, None, 1.0);
        b.submit(Order::market("L", Direction::Long, None));
        b.advance(&bar(0, 300.0, 300.0, 300.0, 300.0));
        assert_eq!(b.position().size, 3.0);

        let mut b = broker().with_margin(None, None, 1.0);
        b.submit(Order::market("L", Direction::Long, Some(0.5)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert!(b.position().is_flat());
    }

    #[test]
    fn an_entry_the_account_cannot_carry_is_not_filled() {
        let mut b = broker().with_margin(Some(100.0), Some(100.0), 0.0);
        b.submit(Order::market("L", Direction::Long, Some(101.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert!(b.position().is_flat());

        // All of the equity still fits.
        let mut b = b.with_sizing(Sizing::PercentOfEquity(100.0));
        b.submit(Order {
            sizing_price: Some(100.0),
            ..Order::market("L", Direction::Long, None)
        });
        b.advance(&bar(1, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 100.0);
    }

    #[test]
    fn a_point_of_price_is_worth_the_point_value() {
        let mut b = broker()
            .with_pointvalue(50.0)
            .with_commission(Commission::Percent(0.1))
            .with_sizing(Sizing::Cash(10_000.0));
        // One contract is worth 100 x 50.
        b.submit(Order::market("L", Direction::Long, None));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        assert_eq!(b.position().size, 2.0);
        assert_eq!(b.equity(101.0), 10_000.0 + 100.0 - 10.0);
        b.submit(close("L"));
        b.advance(&bar(1, 102.0, 102.0, 102.0, 102.0));
        let trade = &b.closed_trades()[0];
        assert_eq!(trade.cost(), 10_000.0);
        assert!((trade.profit(0.0) - (200.0 - 10.0 - 10.2)).abs() < 1e-9);
        assert!((b.equity(102.0) - 10_000.0 - trade.profit(0.0)).abs() < 1e-9);
    }

    #[test]
    fn trading_days_follow_the_symbols_timezone() {
        // 2026-01-05 23:00 and 2026-01-06 00:30 UTC: one evening in New York.
        let (evening, night) = (1_767_654_000_000, 1_767_659_400_000);
        for (zone, filled) in [("America/New_York", 1.0), ("", -1.0)] {
            let mut b = broker().with_timezone(zone);
            b.set_risk(RiskRule::MaxIntradayFilledOrders(1));
            b.submit(Order::market("a", Direction::Long, Some(1.0)));
            b.advance(&bar_at(0, evening, 100.0, 100.0, 100.0, 100.0));
            b.submit(Order::market("b", Direction::Short, Some(1.0)));
            b.advance(&bar_at(1, night, 100.0, 100.0, 100.0, 100.0));
            assert_eq!(b.position().size, filled, "{zone}");
        }
    }

    /// A long from 100 with a stop at 95 and a target at 105.
    fn bracketed() -> BarBroker<PineFills> {
        let mut b = broker();
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        b.submit_exit(Exit {
            stop: Some(95.0),
            limit: Some(105.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });
        b
    }

    #[test]
    fn the_side_nearer_the_open_is_reached_first() {
        for (open, filled_at) in [(102.0, 105.0), (98.0, 95.0)] {
            let mut b = bracketed();
            b.advance(&bar(1, open, 106.0, 94.0, 100.0));
            assert_eq!(b.closed_trades()[0].exit_price, Some(filled_at), "{open}");
        }
    }

    #[test]
    fn a_short_takes_its_target_when_the_low_comes_first() {
        let mut b = broker();
        b.submit(Order::market("S", Direction::Short, Some(1.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        b.submit_exit(Exit {
            stop: Some(105.0),
            limit: Some(95.0),
            ..Exit::resting("X", Some("S".into()), None, None)
        });
        b.advance(&bar(1, 98.0, 106.0, 94.0, 100.0));
        assert_eq!(b.closed_trades()[0].exit_price, Some(95.0));
    }

    #[test]
    fn an_exit_sees_only_what_follows_its_entry() {
        let mut b = broker();
        b.submit(Order {
            kind: OrderKind::Stop(103.0),
            ..Order::market("L", Direction::Long, Some(1.0))
        });
        b.submit_exit(Exit {
            stop: Some(97.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });
        // Down to 96 first, then up through the entry: the stop-loss level was
        // passed before there was anything to protect.
        b.advance(&bar(0, 99.0, 106.0, 96.0, 104.0));
        assert_eq!(b.position().size, 1.0);

        // High first: in at 103, then the fall to 96 takes the stop-loss.
        let mut b = broker();
        b.submit(Order {
            kind: OrderKind::Stop(103.0),
            ..Order::market("L", Direction::Long, Some(1.0))
        });
        b.submit_exit(Exit {
            stop: Some(97.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });
        b.advance(&bar(0, 102.0, 104.0, 96.0, 100.0));
        assert_eq!(b.closed_trades()[0].exit_price, Some(97.0));
    }

    #[test]
    fn of_two_resting_orders_the_one_reached_first_fills_first() {
        for (open, filled_at) in [(101.0, 105.0), (99.0, 95.0)] {
            let mut b = broker();
            // Submitted buy first, whichever way the bar goes.
            for (id, kind) in [
                ("up", OrderKind::Stop(105.0)),
                ("down", OrderKind::Limit(95.0)),
            ] {
                b.submit(Order {
                    kind,
                    oca_name: Some("G".into()),
                    oca_type: OcaType::Cancel,
                    ..Order::market(id, Direction::Long, Some(1.0))
                });
            }
            b.advance(&bar(0, open, 106.0, 94.0, 100.0));
            assert_eq!(b.position().avg_price, filled_at, "{open}");
        }
    }

    #[test]
    fn a_trailing_stop_armed_after_the_low_waits_for_a_retrace() {
        let mut b = broker().with_mintick(1.0);
        b.submit(Order::market("L", Direction::Long, Some(1.0)));
        b.advance(&bar(0, 100.0, 100.0, 100.0, 100.0));
        b.submit_exit(Exit {
            trail_points: Some(4.0),
            trail_offset: Some(5.0),
            ..Exit::resting("X", Some("L".into()), None, None)
        });
        // Low first, so the low 99 cannot take the stop the later high 110 set.
        b.advance(&bar(1, 100.0, 110.0, 99.0, 108.0));
        assert_eq!(b.position().size, 1.0);
        // It carries over at 105, and a gap below fills at the open.
        b.advance(&bar(2, 103.0, 104.0, 102.0, 103.0));
        assert_eq!(b.closed_trades()[0].exit_price, Some(103.0));
    }
}
