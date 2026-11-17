//! Small JNI helpers shared by UrlRequest + openConnection paths.

use jni::objects::{JObject, JString, JValue};
use jni::JNIEnv;

use crate::error::NetError;

pub(crate) fn jstring_to_string(env: &mut JNIEnv<'_>, obj: JObject<'_>) -> Result<String, NetError> {
    let js = JString::from(obj);
    env.get_string(&js)
        .map(|s| s.into())
        .map_err(|e| NetError::Io(format!("JString: {e}")))
}

/// Walk `Map<String, List<String>>` (header maps from URLConnection / UrlResponseInfo).
pub(crate) fn for_each_string_list_map(
    env: &mut JNIEnv<'_>,
    map: &JObject<'_>,
    mut on_pair: impl FnMut(&str, &str),
) -> Result<(), NetError> {
    if map.is_null() {
        return Ok(());
    }
    let entry_set = env
        .call_method(map, "entrySet", "()Ljava/util/Set;", &[])
        .map_err(|e| NetError::Io(format!("entrySet: {e}")))?
        .l()
        .map_err(|e| NetError::Io(format!("Set: {e}")))?;
    let iter = env
        .call_method(&entry_set, "iterator", "()Ljava/util/Iterator;", &[])
        .map_err(|e| NetError::Io(format!("iterator: {e}")))?
        .l()
        .map_err(|e| NetError::Io(format!("Iterator: {e}")))?;

    loop {
        let has = env
            .call_method(&iter, "hasNext", "()Z", &[])
            .map_err(|e| NetError::Io(format!("hasNext: {e}")))?
            .z()
            .unwrap_or(false);
        if !has {
            break;
        }
        let entry = env
            .call_method(&iter, "next", "()Ljava/lang/Object;", &[])
            .map_err(|e| NetError::Io(format!("next: {e}")))?
            .l()
            .map_err(|e| NetError::Io(format!("entry: {e}")))?;
        let key = env
            .call_method(&entry, "getKey", "()Ljava/lang/Object;", &[])
            .map_err(|e| NetError::Io(format!("getKey: {e}")))?
            .l()
            .map_err(|e| NetError::Io(format!("key: {e}")))?;
        if key.is_null() {
            continue;
        }
        let key_s = jstring_to_string(env, key)?;
        let values = env
            .call_method(&entry, "getValue", "()Ljava/lang/Object;", &[])
            .map_err(|e| NetError::Io(format!("getValue: {e}")))?
            .l()
            .map_err(|e| NetError::Io(format!("values: {e}")))?;
        let size = env
            .call_method(&values, "size", "()I", &[])
            .map_err(|e| NetError::Io(format!("size: {e}")))?
            .i()
            .unwrap_or(0);
        for i in 0..size {
            let v = env
                .call_method(&values, "get", "(I)Ljava/lang/Object;", &[JValue::Int(i)])
                .map_err(|e| NetError::Io(format!("list get: {e}")))?
                .l()
                .map_err(|e| NetError::Io(format!("value: {e}")))?;
            if v.is_null() {
                continue;
            }
            let v_s = jstring_to_string(env, v)?;
            on_pair(&key_s, &v_s);
        }
    }
    Ok(())
}
