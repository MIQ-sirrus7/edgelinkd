use rquickjs::{Ctx, Function, IntoJs, Value, class::Trace};
use rquickjs::{Exception, prelude::*};

use crate::runtime::context::Context as RedContext;
use crate::utils::async_util::SyncWaitableFuture;

use super::{UndefinableVariant, Variant};

#[derive(Clone, Trace)]
#[rquickjs::class(frozen)]
pub(super) struct ContextClass {
    #[qjs(skip_trace)]
    pub red_ctx: RedContext,
}

unsafe impl<'js> rquickjs::JsLifetime<'js> for ContextClass {
    type Changed<'to> = ContextClass;
}

fn store_and_callback<'js>(
    store: Opt<Value<'js>>,
    callback: Opt<Function<'js>>,
) -> rquickjs::Result<(Option<String>, Option<Function<'js>>)> {
    match store.0 {
        Some(value) if value.is_function() && callback.0.is_none() => Ok((None, Some(value.get()?))),
        Some(value) if !value.is_undefined() && !value.is_null() => Ok((Some(value.get()?), callback.0)),
        _ => Ok((None, callback.0)),
    }
}

fn context_keys(keys: &Value<'_>) -> rquickjs::Result<Vec<String>> {
    if keys.is_array() { keys.get() } else { Ok(vec![keys.get()?]) }
}

#[allow(non_snake_case)]
#[rquickjs::methods]
impl ContextClass {
    #[qjs(skip)]
    pub fn new(red_ctx: RedContext) -> Self {
        ContextClass { red_ctx }
    }

    #[qjs(rename = "get")]
    pub fn get<'js>(
        self,
        keys: Value<'js>,
        store: Opt<Value<'js>>,
        cb: Opt<Function<'js>>,
        ctx: Ctx<'js>,
    ) -> rquickjs::Result<Value<'js>> {
        let multiple = keys.is_array();
        let keys = context_keys(&keys)?;
        let (store, callback) = store_and_callback(store, cb)?;
        let read = async move {
            let mut values = Vec::with_capacity(keys.len());
            for key in keys {
                values.push(UndefinableVariant(self.red_ctx.get_one(store.as_deref(), &key, &[]).await));
            }
            values
        };
        if let Some(callback) = callback {
            let async_ctx = ctx.clone();
            ctx.spawn(async move {
                let args = (Value::new_undefined(async_ctx.clone()), Rest(read.await));
                if let Err(e) = callback.call::<_, ()>(args).catch(&async_ctx) {
                    log::error!("Context get callback failed: {e}");
                }
            });
            Ok(Value::new_undefined(ctx))
        } else {
            let mut values = read.wait();
            if multiple { values.into_js(&ctx) } else { values.pop().unwrap_or(UndefinableVariant(None)).into_js(&ctx) }
        }
    }

    #[qjs(rename = "set")]
    pub fn set<'js>(
        self,
        keys: Value<'js>,
        values: Value<'js>,
        store: Opt<Value<'js>>,
        cb: Opt<Function<'js>>,
        ctx: Ctx<'js>,
    ) -> rquickjs::Result<()> {
        let multiple = keys.is_array();
        let keys = context_keys(&keys)?;
        let (store, callback) = store_and_callback(store, cb)?;
        let values = if multiple && values.is_array() { values.get::<Vec<Value>>()? } else { vec![values] };
        let mut entries = Vec::with_capacity(keys.len());
        for (index, key) in keys.into_iter().enumerate() {
            let value = match values.get(index) {
                Some(value) if value.is_undefined() => None,
                Some(value) => Some(value.get::<Variant>()?),
                None => Some(Variant::Null),
            };
            entries.push((key, value));
        }
        let write = async move {
            for (key, value) in entries {
                self.red_ctx.set_one(store.as_deref(), &key, value, &[]).await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        if let Some(callback) = callback {
            let async_ctx = ctx.clone();
            ctx.spawn(async move {
                let result = match write.await {
                    Ok(()) => callback.call::<_, ()>((Value::new_undefined(async_ctx.clone()),)),
                    Err(e) => Exception::from_message(async_ctx.clone(), &e.to_string())
                        .and_then(|error| callback.call::<_, ()>((error,))),
                };
                if let Err(e) = result.catch(&async_ctx) {
                    log::error!("Context set callback failed: {e}");
                }
            });
        } else {
            write.wait().map_err(|e| Exception::throw_message(&ctx, &e.to_string()))?;
        }
        Ok(())
    }

    #[qjs(rename = "keys")]
    pub fn keys<'js>(
        self,
        store: Opt<Value<'js>>,
        cb: Opt<Function<'js>>,
        ctx: Ctx<'js>,
    ) -> rquickjs::Result<Value<'js>> {
        let (store, callback) = store_and_callback(store, cb)?;
        let async_ctx = ctx.clone();
        if let Some(cb) = callback {
            // User provides the callback, we do it in async
            ctx.spawn(async move {
                match self.red_ctx.keys(store.as_deref()).await {
                    Some(ctx_keys) => {
                        let args = (Value::new_undefined(async_ctx.clone()), ctx_keys.into_js(&async_ctx));
                        cb.call::<_, ()>(args).unwrap();
                    }
                    None => {
                        let args = (Value::new_undefined(async_ctx.clone()), Value::new_undefined(async_ctx.clone()));
                        cb.call::<_, ()>(args).unwrap();
                    }
                }
            });
            Ok(Value::new_undefined(ctx.clone()))
        } else {
            // No callback, we do it in sync
            match async move { self.red_ctx.keys(store.as_deref()).await }.wait() {
                Some(ctx_keys) => ctx_keys.into_js(&ctx),
                None => Ok(Value::new_undefined(ctx.clone())),
            }
        }
    }
}
