//! Object detection on the Edge TPU through TensorFlow Lite's C API.
//!
//! Both libraries are loaded at run time, so building needs neither.

use crate::Result;
use libloading::{Library, Symbol};
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr::null;

type Ptr = *mut c_void;

#[derive(Debug, Clone)]
pub struct Detection {
    /// Zero-based COCO class id (0 = person).
    pub class: usize,
    pub score: f32,
    /// ymin, xmin, ymax, xmax as fractions of the frame.
    pub bbox: [f32; 4],
}

pub struct Detector {
    interpreter: Ptr,
    options: Ptr,
    delegate: Ptr,
    model: Ptr,
    input: *mut u8,
    outputs: [(*const f32, usize); 4],
    pub width: usize,
    pub height: usize,
    tflite: Library,
    edgetpu: Library,
}

/// Looks up a C function. The caller must give its true signature.
unsafe fn sym<'a, T>(lib: &'a Library, name: &str) -> Result<Symbol<'a, T>> {
    Ok(unsafe { lib.get(name) }?)
}

/// Loads a library that stays loaded until the process ends. libedgetpu aborts
/// when loaded again after an unload: it registers its command-line flags in
/// abseil's libraries twice.
fn load(path: &str) -> Result<Library> {
    use libloading::os::unix::{Library as Unix, RTLD_LOCAL, RTLD_NOW};
    // SAFETY: both libraries only run ordinary initialisers on load.
    Ok(unsafe { Unix::open(Some(path), RTLD_NOW | RTLD_LOCAL | libc::RTLD_NODELETE) }?.into())
}

impl Detector {
    pub fn new(tflite_path: &str, model_path: &str) -> Result<Self> {
        let path = CString::new(model_path)?;
        // SAFETY: signatures follow tensorflow/lite/c/c_api.h and edgetpu_c.h.
        // Drop frees whatever was created if a later step fails.
        unsafe {
            let mut d = Self {
                interpreter: null::<c_void>() as Ptr, options: null::<c_void>() as Ptr,
                delegate: null::<c_void>() as Ptr, model: null::<c_void>() as Ptr,
                input: std::ptr::null_mut(), outputs: [(null(), 0); 4], width: 0, height: 0,
                tflite: load(tflite_path)?, edgetpu: load("libedgetpu.so.1")?,
            };
            d.model = sym::<unsafe extern "C" fn(*const c_char) -> Ptr>(&d.tflite, "TfLiteModelCreateFromFile")?(path.as_ptr());
            if d.model.is_null() {
                return Err(format!("cannot load model {model_path}").into());
            }
            const USB: c_int = 1; // EDGETPU_APEX_USB
            d.delegate = sym::<unsafe extern "C" fn(c_int, *const c_char, *const c_void, usize) -> Ptr>(
                &d.edgetpu, "edgetpu_create_delegate")?(USB, null(), null(), 0);
            if d.delegate.is_null() {
                return Err("no Edge TPU available (is another process using it?)".into());
            }
            d.options = sym::<unsafe extern "C" fn() -> Ptr>(&d.tflite, "TfLiteInterpreterOptionsCreate")?();
            sym::<unsafe extern "C" fn(Ptr, Ptr)>(&d.tflite, "TfLiteInterpreterOptionsAddDelegate")?(d.options, d.delegate);
            d.interpreter = sym::<unsafe extern "C" fn(Ptr, Ptr) -> Ptr>(&d.tflite, "TfLiteInterpreterCreate")?(d.model, d.options);
            if d.interpreter.is_null() {
                return Err("cannot create interpreter".into());
            }
            if sym::<unsafe extern "C" fn(Ptr) -> c_int>(&d.tflite, "TfLiteInterpreterAllocateTensors")?(d.interpreter) != 0 {
                return Err("cannot allocate tensors".into());
            }
            let data = sym::<unsafe extern "C" fn(Ptr) -> Ptr>(&d.tflite, "TfLiteTensorData")?;
            let bytes = sym::<unsafe extern "C" fn(Ptr) -> usize>(&d.tflite, "TfLiteTensorByteSize")?;
            let kind = sym::<unsafe extern "C" fn(Ptr) -> c_int>(&d.tflite, "TfLiteTensorType")?;
            let dim = sym::<unsafe extern "C" fn(Ptr, i32) -> i32>(&d.tflite, "TfLiteTensorDim")?;
            let t = sym::<unsafe extern "C" fn(Ptr, i32) -> Ptr>(&d.tflite, "TfLiteInterpreterGetInputTensor")?(d.interpreter, 0);
            let (h, w) = (dim(t, 1) as usize, dim(t, 2) as usize);
            const UINT8: c_int = 3;
            const FLOAT32: c_int = 1;
            if kind(t) != UINT8 || bytes(t) != w * h * 3 {
                return Err("model input is not 8-bit RGB".into());
            }
            let input = data(t).cast();
            let output = sym::<unsafe extern "C" fn(Ptr, i32) -> Ptr>(&d.tflite, "TfLiteInterpreterGetOutputTensor")?;
            let count = sym::<unsafe extern "C" fn(Ptr) -> i32>(&d.tflite, "TfLiteInterpreterGetOutputTensorCount")?(d.interpreter);
            if count != 4 {
                return Err("model is not an SSD with postprocessing".into());
            }
            let mut outputs = [(null(), 0); 4];
            for (i, o) in outputs.iter_mut().enumerate() {
                let t = output(d.interpreter, i as i32);
                if kind(t) != FLOAT32 {
                    return Err("model output is not float".into());
                }
                *o = (data(t).cast_const().cast(), bytes(t) / 4);
            }
            // TF1 models give boxes, classes, scores, count; TF2 ones scores, boxes, count, classes
            if outputs[3].1 != 1 {
                let [scores, boxes, count, classes] = outputs;
                outputs = [boxes, classes, scores, count];
            }
            if outputs[3].1 != 1 || outputs[0].1 != outputs[2].1 * 4 || outputs[1].1 != outputs[2].1 {
                return Err("unexpected model outputs".into());
            }
            (d.width, d.height, d.input, d.outputs) = (w, h, input, outputs);
            Ok(d)
        }
    }

    /// The model's input image (RGB, `width` x `height`), to fill before `run`.
    pub fn input(&mut self) -> &mut [u8] {
        // SAFETY: size checked in new(); the tensor lives as long as the interpreter.
        unsafe { std::slice::from_raw_parts_mut(self.input, self.width * self.height * 3) }
    }

    pub fn run(&mut self, min_score: f32) -> Result<Vec<Detection>> {
        // SAFETY: valid interpreter; output pointers and lengths come from its tensors.
        let [boxes, classes, scores, count] = unsafe {
            if sym::<unsafe extern "C" fn(Ptr) -> c_int>(&self.tflite, "TfLiteInterpreterInvoke")?(self.interpreter) != 0 {
                return Err("inference failed".into());
            }
            self.outputs.map(|(p, n)| std::slice::from_raw_parts(p, n))
        };
        let n = count.first().map_or(0, |c| *c as usize);
        Ok(boxes.as_chunks::<4>().0.iter().zip(classes).zip(scores).take(n)
            .filter(|(_, s)| **s >= min_score)
            .map(|((b, c), s)| Detection { class: *c as usize, score: *s, bbox: [b[0], b[1], b[2], b[3]] })
            .collect())
    }
}

impl Drop for Detector {
    fn drop(&mut self) {
        // SAFETY: each object is deleted once, the interpreter before what it uses.
        unsafe {
            for (lib, name, p) in [
                (&self.tflite, "TfLiteInterpreterDelete", self.interpreter),
                (&self.tflite, "TfLiteInterpreterOptionsDelete", self.options),
                (&self.edgetpu, "edgetpu_free_delegate", self.delegate),
                (&self.tflite, "TfLiteModelDelete", self.model),
            ] {
                if !p.is_null() && let Ok(f) = sym::<unsafe extern "C" fn(Ptr)>(lib, name) {
                    f(p);
                }
            }
        }
    }
}
