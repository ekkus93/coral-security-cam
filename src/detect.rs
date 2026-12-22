//! Object detection on the Edge TPU through TensorFlow Lite's C API.
//!
//! Both libraries are loaded at run time, so building needs neither.

use crate::Result;
use libloading::{Library, Symbol};
use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr::null;

type Ptr = *mut c_void;

const FLOAT32: c_int = 1;
const UINT8: c_int = 3;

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
    input: (*mut u8, usize),
    outputs: [(*const f32, usize); 4],
    width: usize,
    height: usize,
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

/// What TensorFlow Lite says about a tensor, to be checked before using `data`.
struct Tensor {
    data: Ptr,
    kind: c_int,
    dims: Vec<i32>,
    bytes: usize,
}

/// Number of elements of type `T`, if the tensor really holds that many.
fn elements<T>(t: &Tensor, kind: c_int, name: &str) -> Result<usize> {
    if t.kind != kind {
        return Err(format!("{name} has type {}, expected {kind}", t.kind).into());
    }
    let n = t.dims.iter().try_fold(1usize, |n, &d| n.checked_mul(usize::try_from(d).ok().filter(|d| *d > 0)?))
        .ok_or_else(|| format!("{name} has invalid dimensions {:?}", t.dims))?;
    if n.checked_mul(size_of::<T>()) != Some(t.bytes) || t.bytes > isize::MAX as usize {
        return Err(format!("{name} has {} bytes, not what {:?} needs", t.bytes, t.dims).into());
    }
    if t.data.is_null() || !t.data.cast::<T>().is_aligned() {
        return Err(format!("{name} has no usable data").into());
    }
    Ok(n)
}

/// Width, height, and pointer and length of the only input, an RGB image.
fn input_image(inputs: &[Option<Tensor>]) -> Result<(usize, usize, (*mut u8, usize))> {
    let [t] = inputs else { return Err(format!("model has {} inputs, expected 1", inputs.len()).into()) };
    let t = t.as_ref().ok_or("model input is missing")?;
    let len = elements::<u8>(t, UINT8, "model input")?;
    let [1, h, w, 3] = t.dims[..] else { return Err(format!("model input is not an RGB image: {:?}", t.dims).into()) };
    Ok((w as usize, h as usize, (t.data.cast(), len)))
}

/// Pointers and lengths of an SSD's outputs: boxes, classes, scores, count.
fn ssd_outputs(outputs: &[Option<Tensor>]) -> Result<[(*const f32, usize); 4]> {
    let [Some(a), Some(b), Some(c), Some(d)] = outputs else {
        return Err("model is not an SSD with postprocessing (4 outputs)".into());
    };
    // TF1 models give boxes, classes, scores, count; TF2 ones scores, boxes, count, classes
    let [boxes, classes, scores, count] = if a.dims.len() == 3 { [a, b, c, d] } else { [b, d, a, c] };
    let n = match boxes.dims[..] {
        [1, n, 4] => n,
        _ => return Err(format!("unexpected model boxes {:?}", boxes.dims).into()),
    };
    if classes.dims != [1, n] || scores.dims != [1, n] || count.dims != [1] {
        return Err(format!("unexpected model outputs {:?} {:?} {:?}", classes.dims, scores.dims, count.dims).into());
    }
    let floats = |t: &Tensor| Ok::<_, crate::Error>((t.data.cast_const().cast(), elements::<f32>(t, FLOAT32, "model output")?));
    Ok([floats(boxes)?, floats(classes)?, floats(scores)?, floats(count)?])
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
                input: (std::ptr::null_mut(), 0), outputs: [(null(), 0); 4], width: 0, height: 0,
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
            let rank = sym::<unsafe extern "C" fn(Ptr) -> i32>(&d.tflite, "TfLiteTensorNumDims")?;
            let dim = sym::<unsafe extern "C" fn(Ptr, i32) -> i32>(&d.tflite, "TfLiteTensorDim")?;
            let describe = |t: Ptr| (!t.is_null()).then(|| Tensor {
                data: data(t), kind: kind(t), bytes: bytes(t),
                // an unknown (-1) or absurd rank gives no dimensions, which no check accepts
                dims: (0..match rank(t) { n @ 0..=8 => n, _ => 0 }).map(|i| dim(t, i)).collect(),
            });
            // asks for no more tensors than there are, and no more than needed to see a wrong count
            let tensors = |count: &str, get: &str| -> Result<Vec<Option<Tensor>>> {
                let n = sym::<unsafe extern "C" fn(Ptr) -> i32>(&d.tflite, count)?(d.interpreter);
                let get = sym::<unsafe extern "C" fn(Ptr, i32) -> Ptr>(&d.tflite, get)?;
                Ok((0..n.min(5)).map(|i| describe(get(d.interpreter, i))).collect())
            };
            let inputs = tensors("TfLiteInterpreterGetInputTensorCount", "TfLiteInterpreterGetInputTensor")?;
            let (w, h, input) = input_image(&inputs)?;
            let outputs = ssd_outputs(&tensors("TfLiteInterpreterGetOutputTensorCount", "TfLiteInterpreterGetOutputTensor")?)?;
            (d.width, d.height, d.input, d.outputs) = (w, h, input, outputs);
            Ok(d)
        }
    }

    pub fn width(&self) -> usize { self.width }

    pub fn height(&self) -> usize { self.height }

    /// The model's input image (RGB, `width` x `height`), to fill before `run`.
    pub fn input(&mut self) -> &mut [u8] {
        let (ptr, len) = self.input;
        // SAFETY: pointer and length checked in new(); the tensor lives as long as the interpreter.
        unsafe { std::slice::from_raw_parts_mut(ptr, len) }
    }

    pub fn run(&mut self, min_score: f32) -> Result<Vec<Detection>> {
        // SAFETY: valid interpreter; output pointers and lengths were checked in new().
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A tensor with consistent metadata; its pointer is never read.
    fn tensor(kind: c_int, dims: &[i32]) -> Option<Tensor> {
        let size = if kind == FLOAT32 { 4 } else { 1 };
        let bytes = dims.iter().map(|&d| d as usize).product::<usize>() * size;
        Some(Tensor { data: std::ptr::without_provenance_mut(64), kind, dims: dims.to_vec(), bytes })
    }

    fn floats(shapes: [&[i32]; 4]) -> Vec<Option<Tensor>> { shapes.map(|d| tensor(FLOAT32, d)).into() }

    #[test]
    fn accepts_an_rgb_input() {
        let (w, h, (_, len)) = input_image(&[tensor(UINT8, &[1, 300, 320, 3])]).unwrap();
        assert_eq!((w, h, len), (320, 300, 288_000));
    }

    #[test]
    fn rejects_bad_inputs() {
        let good = || tensor(UINT8, &[1, 2, 2, 3]).unwrap();
        assert!(input_image(&[]).is_err() && input_image(&[None]).is_err());
        assert!(input_image(&[Some(good()), Some(good())]).is_err());
        for dims in [&[][..], &[2, 2, 3], &[2, 2, 2, 3], &[1, 2, 2, 4], &[1, 0, 2, 3], &[1, -1, -2, 3], &[1, 2, 2, 3, 1]] {
            let t = Tensor { dims: dims.to_vec(), ..good() };
            assert!(input_image(&[Some(t)]).is_err(), "{dims:?}");
        }
        for t in [
            Tensor { kind: FLOAT32, ..good() },
            Tensor { bytes: 11, ..good() },
            Tensor { bytes: 13, ..good() },
            Tensor { data: std::ptr::null_mut(), ..good() },
            // the product overflows
            Tensor { dims: vec![i32::MAX; 4], ..good() },
        ] {
            assert!(input_image(&[Some(t)]).is_err());
        }
    }

    #[test]
    fn reads_both_ssd_layouts() {
        let tf1 = ssd_outputs(&floats([&[1, 20, 4], &[1, 20], &[1, 20], &[1]])).unwrap();
        assert_eq!(tf1.map(|o| o.1), [80, 20, 20, 1]);
        // told apart by shape, so that even a single box is no problem
        for n in [1, 20] {
            let mut t = floats([&[1, n], &[1, n, 4], &[1], &[1, n]]);
            for (i, t) in t.iter_mut().enumerate() { t.as_mut().unwrap().data = std::ptr::without_provenance_mut(64 * (i + 1)) }
            let tf2 = ssd_outputs(&t).unwrap();
            assert_eq!(tf2.map(|o| o.0.addr() / 64), [2, 4, 1, 3]);
            assert_eq!(tf2.map(|o| o.1), [n as usize * 4, n as usize, n as usize, 1]);
        }
    }

    #[test]
    fn rejects_bad_outputs() {
        let good = || floats([&[1, 20, 4], &[1, 20], &[1, 20], &[1]]);
        assert!(ssd_outputs(&good()[..3]).is_err());
        let mut five = good();
        five.push(tensor(FLOAT32, &[1]));
        assert!(ssd_outputs(&five).is_err());
        let mut missing = good();
        missing[2] = None;
        assert!(ssd_outputs(&missing).is_err());
        for (i, dims) in [(0, &[1, 20, 5][..]), (0, &[20, 4]), (1, &[1, 19]), (2, &[20]), (3, &[2]), (3, &[])] {
            let mut t = good();
            t[i] = tensor(FLOAT32, dims);
            assert!(ssd_outputs(&t).is_err(), "{i} {dims:?}");
        }
        for i in 0..4 {
            let spoil: [fn(&mut Tensor); 4] = [
                |t| t.kind = UINT8, |t| t.bytes -= 1, |t| t.data = std::ptr::null_mut(),
                |t| t.data = std::ptr::without_provenance_mut(65),
            ];
            for f in spoil {
                let mut t = good();
                f(t[i].as_mut().unwrap());
                assert!(ssd_outputs(&t).is_err(), "output {i}");
            }
        }
    }
}
