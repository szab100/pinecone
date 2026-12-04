//! The `fill(id1, id2, color, title, transp)` global function.
//!
//! Fills the area between two plots or hlines. The ids come from `plot`/`hline`
//! (which may be `na`); the fill is recorded via [`FillOutput`].

use pine_builtin_macro::BuiltinFunction;
use pine_core::{Color, FillObject, FillOutput, FillRef, PineOutput};
use pine_interpreter::{Interpreter, RuntimeError, Value};

/// fill(id1, id2, color, title, transp, ...)
#[derive(BuiltinFunction)]
#[builtin(name = "fill", output = FillOutput)]
struct Fill<O: PineOutput + FillOutput> {
    #[arg(default = Value::Na)]
    id1: Value<O>,
    #[arg(default = Value::Na)]
    id2: Value<O>,
    #[arg(default = None)]
    color: Option<Color>,
    #[arg(default = "")]
    title: String,
    #[arg(default = None)]
    transp: Option<f64>,
}

impl<O: PineOutput + FillOutput> Fill<O> {
    fn execute(
        &self,
        ctx: &mut Interpreter<O>,
    ) -> Result<Value<O>, RuntimeError> {
        let _ = self.transp;
        ctx.output.add_fill(FillObject {
            id1: fill_ref(&self.id1),
            id2: fill_ref(&self.id2),
            color: self.color.clone(),
            title: self.title.clone(),
        });
        Ok(Value::Na)
    }
}

/// The `fill` global function value.
/// A plot handle (from `plot(...)`) or an hline id (from `hline(...)`).
fn fill_ref<O: PineOutput>(value: &Value<O>) -> Option<FillRef> {
    if let Some(index) = crate::plot::plot_index(value) {
        return Some(FillRef::Plot(index));
    }
    match value {
        Value::Number(n) if n.is_finite() && *n >= 0.0 => Some(FillRef::Hline(*n as usize)),
        Value::Int(n) if *n >= 0 => Some(FillRef::Hline(*n as usize)),
        _ => None,
    }
}

pub fn register<O: PineOutput + FillOutput>() -> Value<O> {
    Fill::<O>::builtin_value()
}
