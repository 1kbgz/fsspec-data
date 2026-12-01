use super::{
    dispatch::{self, Object},
    operation::*,
    *,
};
use crate::{ViewRenderer, DEFAULT_VIEW_RENDERERS};
use std::io::Read;

pub(super) struct ForeignRenderer(pub Handle);
impl ViewRenderer for ForeignRenderer {
    fn render(&self, value: &Value) -> Result<Vec<u8>> {
        let response = self.0.call(RENDER_VIEW, value.clone(), None, None, None)?;
        let mut bytes = Vec::new();
        adapters::ForeignRaw(response.handle).read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}
fn text<'a>(args: &'a Value, name: &str) -> Result<&'a str> {
    args[name]
        .as_str()
        .ok_or_else(|| invalid(format!("missing or invalid {name}")))
}
pub(super) fn registry(op: u32, args: Value, child: Option<&Handle>) -> Result<Response> {
    match op {
        REGISTER_VIEW_RENDERER => {
            let child = child.ok_or_else(|| invalid("missing renderer handle"))?;
            DEFAULT_VIEW_RENDERERS.register(
                text(&args, "facet")?,
                text(&args, "name")?,
                ForeignRenderer(unsafe { child.retain_foreign()? }),
                args["replace"]
                    .as_bool()
                    .ok_or_else(|| invalid("missing replace flag"))?,
            )?;
            Response::value(Value::Null)
        }
        GET_VIEW_RENDERER => {
            match DEFAULT_VIEW_RENDERERS.get(text(&args, "facet")?, text(&args, "name")?)? {
                Some(renderer) => {
                    dispatch::object_response(Object::ViewRenderer(renderer), json!(true))
                }
                None => Response::value(json!(false)),
            }
        }
        VIEW_RENDERERS => Response::value(json!(DEFAULT_VIEW_RENDERERS.names()?)),
        _ => Err(invalid("unsupported view renderer registry operation")),
    }
}
pub(super) fn render(object: &Object, op: u32, value: Value) -> Result<Response> {
    match object {
        Object::ViewRenderer(renderer) if op == RENDER_VIEW => dispatch::object_response(
            Object::Raw(std::sync::Mutex::new(Box::new(std::io::Cursor::new(
                renderer.render(&value)?,
            )))),
            Value::Null,
        ),
        _ => Err(invalid("unsupported view renderer operation")),
    }
}
