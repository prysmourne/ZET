use super::{Api, Obj, Object};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, c_char},
    ptr,
};

impl Api {
    pub fn capture_adapter_info(
        &'static self,
        source: Obj,
        encoder: Obj,
        encoder_name: &str,
    ) -> Value {
        // Only a screen source answers this query for the device it actually
        // hands to the capture API. A camera or compositor has other semantics.
        let source_class = unsafe { *source.cast::<Obj>() };
        let screen =
            unsafe { (self.g_object_class_find_property)(source_class, c"capture-api".as_ptr()) };
        let capture = if screen.is_null() {
            None
        } else {
            self.screen_adapter(source)
        };
        let encoder_luid = self.nvenc_adapter(encoder, encoder_name);
        let same = capture
            .as_ref()
            .and_then(|c| c.1)
            .zip(encoder_luid)
            .map(|(a, b)| a == b);
        json!({
            "captureAdapter": capture.map(|c| c.0),
            "captureAndEncoderSameAdapter": same,
        })
    }

    fn screen_adapter(&'static self, source: Obj) -> Option<(Value, Option<i64>)> {
        let pad = Object::new(self, unsafe {
            (self.gst_element_get_static_pad)(source, c"src".as_ptr())
        })?;
        let query = unsafe { (self.gst_query_new_context)(c"gst.d3d11.device.handle".as_ptr()) };
        if query.is_null() {
            return None;
        }
        // Query the source pad itself. Querying its peer could report a
        // different downstream device. The context and its fields are borrowed.
        let mut context = ptr::null_mut();
        if unsafe { (self.gst_pad_query)(pad.raw(), query) } != 0 {
            unsafe { (self.gst_query_parse_context)(query, &mut context) };
        }
        let result = (!context.is_null()).then(|| unsafe {
            let fields = (self.gst_context_get_structure)(context);
            let model = (self.gst_structure_get_string)(fields, c"description".as_ptr());
            let model = (!model.is_null()).then(|| CStr::from_ptr(model).to_string_lossy());
            let mut hardware = 0;
            let hardware =
                ((self.gst_structure_get_boolean)(fields, c"hardware".as_ptr(), &mut hardware)
                    != 0)
                    .then_some(hardware != 0);
            let mut luid = 0_i64;
            let has_luid =
                (self.gst_structure_get_int64)(fields, c"adapter-luid".as_ptr(), &mut luid) != 0;
            (
                json!({"model": model, "hardware": hardware}),
                (has_luid && luid != 0).then_some(luid),
            )
        });
        unsafe { (self.gst_mini_object_unref)(query) };
        result
    }

    fn nvenc_adapter(&self, encoder: Obj, name: &str) -> Option<i64> {
        // The fixed D3D11 NVENC elements expose the associated adapter as a
        // read-only gint64. Other factories may expose requested preferences.
        if !matches!(name, "nvd3d11h264enc" | "nvd3d11h265enc") {
            return None;
        }
        let property = c"adapter-luid";
        let class = unsafe { *encoder.cast::<Obj>() };
        if unsafe { (self.g_object_class_find_property)(class, property.as_ptr()) }.is_null() {
            return None;
        }
        type Get = unsafe extern "C" fn(Obj, *const c_char, ...);
        let get = unsafe { self._libs.gobject.get::<Get>(b"g_object_get\0").ok()? };
        let mut luid = 0_i64;
        unsafe { get(encoder, property.as_ptr(), &mut luid, ptr::null::<c_char>()) };
        (luid != 0).then_some(luid)
    }
}
