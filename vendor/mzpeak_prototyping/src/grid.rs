use std::collections::HashMap;
use std::hash::Hash;

use mzdata::io::tdf::{MzCalibrationModel2, TimsCalibrationModel2, clamp_u32};
use mzdata::params::{ParamDescribed, ParamLike};
use mzdata::spectrum::bindata::{BuildArrayMapFrom, ByteArrayView};
use mzdata::spectrum::{ArrayType, BinaryArrayMap};
use mzdata::{
    curie,
    params::{CURIE, Param, ParamValue},
};
use mzpeaks::{CentroidLike, DeconvolutedCentroidLike, MZLocated, MassLocated, Tolerance};

#[inline(always)]
fn param_list_to_floats(param: &Param) -> Option<impl Iterator<Item = Option<f64>> + '_> {
    match &param.value {
        mzdata::params::Value::String(_) => None,
        mzdata::params::Value::Float(_) => None,
        mzdata::params::Value::Int(_) => None,
        mzdata::params::Value::Buffer(_) => None,
        mzdata::params::Value::Boolean(_) => None,
        mzdata::params::Value::Empty => None,
        mzdata::params::Value::List(values) => Some(values.iter().map(|v| v.to_f64().ok())),
    }
}

pub trait GridModelLike {
    /// Get the CURIE of the grid model used
    fn grid_type(&self) -> CURIE;
    /// Convert from a real-value coordinate to a grid index
    fn to_index(&self, value: f64) -> u32;
    /// A vectorized implementation of [`Self::to_index`].
    ///
    /// If no implementation is provided, this falls back to the scalar version
    fn to_index_vector<const N: usize>(&self, value: &[f64; N]) -> [u32; N] {
        value.map(|v| self.to_index(v))
    }
    /// Convert from a grid index to a real-value coordinate
    fn from_index(&self, index: u32) -> f64;
    /// A vectorized version of [`Self::from_index`].
    ///
    /// If no implementation is provided, this falls back to the scalar version
    fn from_index_vector<const N: usize>(&self, index: &[u32; N]) -> [f64; N] {
        index.map(|i| self.from_index(i))
    }
    /// Get the parameters of the grid model in their expected serialization order
    fn parameters(&self) -> Vec<f64>;
    /// Construct a grid model from a [`Param`] passed through from another source
    fn from_param(parameters: &Param) -> Option<Self>
    where
        Self: Sized;

    /// Construct a grid model from just the grid type [`CURIE`] and its serialized parameters
    fn from_parameters(grid_type: CURIE, parameters: &[f64]) -> Option<Self>
    where
        Self: Sized;

    /// Compute the round-trip error for encoding `values` with this model.
    ///
    /// If `ppm` is `true`, the error is reported in parts-per-million relative error.
    fn error(&self, values: &[f64], ppm: bool) -> Vec<f64> {
        let mut out = Vec::with_capacity(values.len());
        let it = values.chunks_exact(4);
        let tail = it.remainder();
        if ppm {
            for chunk in it {
                let chunk = chunk.try_into().expect("must have 4 elements");
                let idxs = self.to_index_vector::<4>(chunk);
                let remap = self.from_index_vector::<4>(&idxs);
                for (vt, v) in remap.into_iter().zip(chunk) {
                    out.push((*v - vt) / v * 1e6);
                }
            }
            for v in tail {
                let vt = self.from_index(self.to_index(*v));
                out.push((*v - vt) / v * 1e6);
            }
        } else {
            for chunk in it {
                let chunk = chunk.try_into().expect("must have 4 elements");
                let idxs = self.to_index_vector::<4>(chunk);
                let remap = self.from_index_vector::<4>(&idxs);
                for (vt, v) in remap.into_iter().zip(chunk) {
                    out.push(*v - vt);
                }
            }
            for v in tail {
                let vt = self.from_index(self.to_index(*v));
                out.push(*v - vt);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct LinearGrid {
    pub intercept: f64,
    pub slope: f64,
    pub scale: f64,
}

impl Eq for LinearGrid {}

impl Ord for LinearGrid {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.intercept
            .total_cmp(&other.intercept)
            .then(self.slope.total_cmp(&other.slope))
    }
}

impl LinearGrid {
    pub const ACCESSION: CURIE = curie!(MS:1003824);

    pub fn new(intercept: f64, slope: f64, scale: f64) -> Self {
        Self {
            intercept,
            slope,
            scale,
        }
    }

    pub fn from_param(param: &Param) -> Option<Self> {
        if param.curie() != Some(Self::ACCESSION) {
            return None;
        }
        let mut vals = param_list_to_floats(param)?;
        let intercept = vals.next()??;
        let slope = vals.next()??;
        let scale = vals.next().unwrap_or(Some(1.0))?;
        Some(Self::new(intercept, slope, scale))
    }

    pub fn fit_uniform(values: &[f64], scale: Option<f64>) -> Option<Self> {
        if values.is_empty() {
            return None
        }
        let (v, _) = crate::filter::estimate_median_delta(values.iter().copied());
        let step = v * scale.unwrap_or(1e-3);
        (step.is_finite() && step > 0.0).then(|| Self::new(values[0], step, 1.0))
    }

    pub fn fit(values: &[f64], low: f64, high: f64, scale: f64) -> Option<Self> {
        let slots = u32::MAX;
        let low = low * scale;
        let high = high * scale;
        let step_size = (high - low) / slots as f64;

        macro_rules! xy {
            ($v:ident vector) => {{
                let y = $v.map(|v| v * scale);
                let x = y.map(|y| (y - low) / step_size);
                (x, y)
            }};
            ($v:ident scalar) => {{
                let y = ($v * scale);
                let x = (y - low) / step_size;
                (x, y)
            }};
        }

        let mut ymean = [0.0; 4];
        let mut xmean = [0.0; 4];

        let (it, last) = values.as_chunks::<4>();
        for v in it {
            let (x, y) = xy!(v vector);
            for (y, yo) in y.into_iter().zip(ymean.iter_mut()) {
                *yo += y;
            }
            for (x, xo) in x.into_iter().zip(xmean.iter_mut()) {
                *xo += x;
            }
        }

        let mut ymean = ymean.into_iter().sum::<f64>();
        let mut xmean = xmean.into_iter().sum::<f64>();
        for v in last {
            let (x, y) = xy!(v scalar);
            ymean += y;
            xmean += x;
        }

        ymean = ymean / values.len() as f64;
        let xmean = xmean as f64 / values.len() as f64;

        let mut xdiff = [0.0; 4];
        let mut xydiff = [0.0; 4];

        for v in it {
            let (x, y) = xy!(v vector);
            let xd = x.map(|x| x - xmean);
            let yd = y.map(|y| y - ymean);

            for ((y, x), yo) in yd
                .into_iter()
                .zip(xd.iter().copied())
                .zip(xydiff.iter_mut())
            {
                *yo += y * x;
            }
            for (x, xo) in xd.into_iter().zip(xdiff.iter_mut()) {
                *xo += x.powi(2);
            }
        }

        let mut xydiff = xydiff.into_iter().sum::<f64>();
        let mut xdiff = xdiff.into_iter().sum::<f64>();

        for v in last {
            let (x, y) = xy!(v scalar);
            let xd = x - xmean;
            let yd = y - ymean;

            xydiff += xd * yd;
            xdiff += xd.powi(2);
        }

        let slope = xydiff / xdiff;
        let intercept = ymean - slope * xmean;
        let model = Self::new(intercept, slope, scale);

        if values.is_empty() {
            return Some(model);
        }
        let (min, max) = GridPolicy::minmax(values).unwrap();
        (model.from_index(model.to_index(min)) < model.from_index(model.to_index(max)))
            .then(|| model)
    }
}

impl GridModelLike for LinearGrid {
    fn grid_type(&self) -> CURIE {
        Self::ACCESSION
    }

    fn to_index(&self, value: f64) -> u32 {
        clamp_u32((value * self.scale - self.intercept) / self.slope)
    }

    fn from_index(&self, index: u32) -> f64 {
        (index as f64 * self.slope + self.intercept) / self.scale
    }

    fn to_index_vector<const N: usize>(&self, value: &[f64; N]) -> [u32; N] {
        value
            .map(|v| v.mul_add(self.scale, -self.intercept))
            .map(|v| v / self.slope)
            .map(clamp_u32)
    }

    fn from_index_vector<const N: usize>(&self, index: &[u32; N]) -> [f64; N] {
        let v_index = index.map(f64::from);
        v_index
            .map(|i| i.mul_add(self.slope, self.intercept))
            .map(|v| v / self.scale)
    }

    fn parameters(&self) -> Vec<f64> {
        vec![self.intercept, self.slope, self.scale]
    }

    fn from_param(parameters: &Param) -> Option<Self>
    where
        Self: Sized,
    {
        Self::from_param(parameters)
    }

    fn from_parameters(grid_type: CURIE, parameters: &[f64]) -> Option<Self>
    where
        Self: Sized,
    {
        if parameters.len() > 3 || parameters.len() < 2 || grid_type != Self::ACCESSION {
            return None;
        }
        Some(Self::new(
            parameters[0],
            parameters[1],
            parameters.get(2).copied().unwrap_or(1.0),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct SquareRootLinearGrid {
    pub intercept: f64,
    pub slope: f64,
    pub scale: f64,
}

/// Identify an archive written by a converter version that could omit the fitted
/// square-root scale. A historical converter listed only as an unrelated tool
/// is insufficient evidence for modifying a scientific coordinate.
pub fn legacy_square_root_producer(
    run: Option<&serde_json::Value>,
    processing: Option<&serde_json::Value>,
    software: Option<&serde_json::Value>,
) -> bool {
    let Some(default) = run.and_then(|r| r["default_data_processing_id"].as_str()) else {
        return false;
    };
    let mut conversions = processing.and_then(|v| v.as_array()).into_iter().flatten()
        .filter(|pipeline| pipeline["id"] == default)
        .flat_map(|pipeline| pipeline["methods"].as_array().into_iter().flatten())
        .filter(|method| method["parameters"].as_array().into_iter().flatten()
            .any(|param| param["accession"] == "MS:1000530"));
    let Some(method) = conversions.next() else { return false };
    if conversions.next().is_some() { return false; }
    // Draft 6 writes `software_id`; archives before 0.19.0 wrote `software_reference`.
    let Some(reference) = method["software_id"].as_str().or_else(|| method["software_reference"].as_str()) else { return false };
    if reference != "mzpeak-convert" && !reference.strip_prefix("mzpeak-convert_")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let mut tools = software.and_then(|v| v.as_array()).into_iter().flatten()
        .filter(|tool| tool["id"] == reference);
    let Some(tool) = tools.next() else { return false };
    if tools.next().is_some() || !tool["parameters"].as_array().into_iter().flatten()
        .any(|p| p["accession"] == "MS:1000799" && p["value"] == "mzpeak-convert") {
        return false;
    }
    let Some(version) = tool["version"].as_str() else { return false };
    let mut parts = version.split(['-', '+']).next().unwrap_or("").split('.');
    parts.next() == Some("0")
        && parts.next().and_then(|x| x.parse::<u32>().ok()).is_some_and(|x| x <= 18)
        && parts.next().and_then(|x| x.parse::<u32>().ok()).is_some()
        && parts.next().is_none()
}

// Some older grid writers stored the original acquisition bounds before quantization.
// This is the reader's compatibility tolerance for an explicitly declared model.
// Recovering an omitted coefficient uses a separate, much tighter two-bound test.
const GRID_BOUND_RELATIVE_TOLERANCE: f64 = 1e-4;

pub fn grid_bound_agrees(decoded: f64, stored: f64) -> bool {
    decoded.is_finite() && stored.is_finite()
        && (decoded - stored).abs() <= GRID_BOUND_RELATIVE_TOLERANCE * stored.abs().max(1.0)
}

/// Widen only Parquet preselection. The final predicate uses decoded coordinates
/// and the exact requested interval. Invert the tolerance relative to a stored bound.
pub(crate) fn grid_bound_query_margin(query_endpoint: f64) -> f64 {
    query_endpoint.abs().max(1.0) * (GRID_BOUND_RELATIVE_TOLERANCE / (1.0 - GRID_BOUND_RELATIVE_TOLERANCE))
}

/// Return the historical writer's literal scale only if both independent stored
/// bounds verify it. Never fit a free parameter to the endpoints.
pub fn legacy_square_root_scale(parameters: &[f64], first: u32, last: u32, start: f64, end: f64) -> Option<f64> {
    const HISTORICAL_SCALE: f64 = 0.0005;
    let &[intercept, slope] = parameters else { return None };
    if first >= last || !intercept.is_finite() || !slope.is_finite() || slope <= 0.0
        || !start.is_finite() || !end.is_finite() || start <= 0.0 || start >= end {
        return None;
    }
    let low = f64::from(first) * slope + intercept;
    let high = f64::from(last) * slope + intercept;
    if low <= 0.0 || high <= low { return None; }
    let (low, high) = (low * low, high * high);
    let close = |value: f64, bound: f64| (value - bound).abs() <= 1e-9 * bound;
    (!close(low, start) && !close(high, end)
        && close(low / HISTORICAL_SCALE, start) && close(high / HISTORICAL_SCALE, end))
        .then_some(HISTORICAL_SCALE)
}

impl Eq for SquareRootLinearGrid {}

impl Ord for SquareRootLinearGrid {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.intercept
            .total_cmp(&other.intercept)
            .then(self.slope.total_cmp(&other.slope))
            .then(self.scale.total_cmp(&other.scale))
    }
}

impl SquareRootLinearGrid {
    pub const ACCESSION: CURIE = curie!(MS:1003825);

    pub fn new(intercept: f64, slope: f64, scale: f64) -> Self {
        Self {
            intercept,
            slope,
            scale,
        }
    }

    pub fn from_param(param: &Param) -> Option<Self> {
        if param.curie() != Some(Self::ACCESSION) {
            return None;
        }
        let mut vals = param_list_to_floats(param)?;
        let intercept = vals.next()??;
        let slope = vals.next()??;
        let scale = vals.next().unwrap_or(Some(1.0))?;
        Some(Self::new(intercept, slope, scale))
    }

    pub fn fit(values: &[f64], low: f64, high: f64, scale: f64) -> Option<Self> {
        let slots = u32::MAX;
        let step_size = (high * scale - low * scale) / slots as f64;
        let low_sqrt = (low * scale).sqrt();

        let mut ymean = [0.0; 4];
        let mut xmean = [0.0; 4];

        macro_rules! xy {
            ($v:ident vector) => {{
                let y = $v.map(|v| v * scale).map(|v| v.sqrt());
                let x = y.map(|y| (y - low_sqrt) / step_size);
                (x, y)
            }};
            ($v:ident scalar) => {{
                let y = ($v * scale).sqrt();
                let x = (y - low_sqrt) / step_size;
                (x, y)
            }};
        }

        let (it, last) = values.as_chunks::<4>();
        for v in it {
            let (x, y) = xy!(v vector);
            for (y, yo) in y.into_iter().zip(ymean.iter_mut()) {
                *yo += y;
            }
            for (x, xo) in x.into_iter().zip(xmean.iter_mut()) {
                *xo += x;
            }
        }

        let mut ymean = ymean.into_iter().sum::<f64>();
        let mut xmean = xmean.into_iter().sum::<f64>();
        for v in last {
            let (x, y) = xy!(v scalar);
            ymean += y;
            xmean += x;
        }

        ymean = ymean / values.len() as f64;
        let xmean = xmean as f64 / values.len() as f64;

        let mut xdiff = [0.0; 4];
        let mut xydiff = [0.0; 4];

        for v in it {
            let (x, y) = xy!(v vector);
            let xd = x.map(|x| x - xmean);
            let yd = y.map(|y| y - ymean);

            for ((y, x), yo) in yd
                .into_iter()
                .zip(xd.iter().copied())
                .zip(xydiff.iter_mut())
            {
                *yo += y * x;
            }
            for (x, xo) in xd.into_iter().zip(xdiff.iter_mut()) {
                *xo += x.powi(2);
            }
        }

        let mut xydiff = xydiff.into_iter().sum::<f64>();
        let mut xdiff = xdiff.into_iter().sum::<f64>();

        for v in last {
            let (x, y) = xy!(v scalar);

            let xd = x - xmean;
            let yd = y - ymean;
            xydiff += xd * yd;
            xdiff += xd.powi(2);
        }

        let slope = xydiff / xdiff;
        let intercept = ymean - slope * xmean;
        let model = Self::new(intercept, slope, scale);
        if values.is_empty() {
            return Some(model);
        }

        let (min, max) = GridPolicy::minmax(values).unwrap();
        (model.from_index(model.to_index(min)) < model.from_index(model.to_index(max)))
            .then(|| model)
    }
}

impl GridModelLike for SquareRootLinearGrid {
    fn grid_type(&self) -> CURIE {
        Self::ACCESSION
    }

    fn to_index(&self, value: f64) -> u32 {
        clamp_u32(((value * self.scale).sqrt() - self.intercept) / self.slope)
    }

    fn from_index(&self, index: u32) -> f64 {
        ((index as f64) * self.slope + self.intercept).powi(2) / self.scale
    }

    fn to_index_vector<const N: usize>(&self, value: &[f64; N]) -> [u32; N] {
        value
            .map(|v| (v * self.scale).sqrt())
            .map(|v| v - self.intercept)
            .map(|v| v / self.slope)
            .map(clamp_u32)
    }

    fn from_index_vector<const N: usize>(&self, index: &[u32; N]) -> [f64; N] {
        let v_index = index.map(f64::from);
        v_index
            .map(|i| i.mul_add(self.slope, self.intercept))
            .map(|i| i.powi(2))
            .map(|v| v / self.scale)
    }

    fn parameters(&self) -> Vec<f64> {
        // DELIBERATE DEVIATION: upstream wrote `[b, a]` and dropped the scale, but `from_index`
        // divides by it and the writer fits with scale 5e-4, so a reader (c defaults to 1, PSI-MS
        // `[b, a, c]`) put m/z 849.52 at 0.42. `c` is written whenever it is not 1, so exact
        // `[c0, c1, 1]` rows stay byte-identical.
        if self.scale == 1.0 {
            vec![self.intercept, self.slope]
        } else {
            vec![self.intercept, self.slope, self.scale]
        }
    }

    fn from_param(parameters: &Param) -> Option<Self>
    where
        Self: Sized,
    {
        Self::from_param(parameters)
    }

    fn from_parameters(grid_type: CURIE, parameters: &[f64]) -> Option<Self>
    where
        Self: Sized,
    {
        if parameters.len() > 3 || parameters.len() < 2 || grid_type != Self::ACCESSION {
            return None;
        }
        Some(Self::new(
            parameters[0],
            parameters[1],
            parameters.get(2).copied().unwrap_or(1.0),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimsTofMzGrid2(mzdata::io::tdf::MzCalibrationModel2);

impl TimsTofMzGrid2 {
    pub fn new(mz_calibration_model2: mzdata::io::tdf::MzCalibrationModel2) -> Self {
        Self(mz_calibration_model2)
    }

    /// `MS:1004031` rustims-approximated Bruker timsTOF m/z grid model 1 and 2 parameters (PSI-MS
    /// 4.2.10+), encoded `[c0, c1*, c2, c3, c4, a, b]`: `beta` is `c1*`, the digitizer timebase the
    /// slope `a` and the delay the intercept `b` of `t = a*i + b`.
    pub const ACCESSION: CURIE = curie!(MS:1004031);
    /// DELIBERATE DEVIATION: the placeholder written before PSI-MS assigned `MS:1004031` (archives
    /// through 0.18.0, and mzdata's `as_param`); same parameters, read but never written.
    pub const LEGACY_ACCESSION: CURIE = curie!(MS:9999002);
}

impl From<mzdata::io::tdf::MzCalibrationModel2> for TimsTofMzGrid2 {
    fn from(value: mzdata::io::tdf::MzCalibrationModel2) -> Self {
        Self(value)
    }
}

impl Eq for TimsTofMzGrid2 {}

impl PartialOrd for TimsTofMzGrid2 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimsTofMzGrid2 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.model_type.cmp(&other.0.model_type).then(
            self.0.c0.total_cmp(&other.0.c0).then(
                self.0.beta.total_cmp(&other.0.beta).then(
                    self.0.c2.total_cmp(&other.0.c2).then(
                        self.0.c3.total_cmp(&other.0.c3).then(
                            self.0.c4.total_cmp(&other.0.c4).then(
                                self.0
                                    .digitizer_timebase
                                    .total_cmp(&other.0.digitizer_timebase)
                                    .then(
                                        self.0.digitizer_delay.total_cmp(&other.0.digitizer_delay),
                                    ),
                            ),
                        ),
                    ),
                ),
            ),
        )
    }
}

impl GridModelLike for TimsTofMzGrid2 {
    fn grid_type(&self) -> CURIE {
        Self::ACCESSION
    }

    fn to_index(&self, value: f64) -> u32 {
        use timsrust::converters::ConvertableDomain;
        mzdata::io::tdf::clamp_u32(self.0.invert(value))
    }

    fn from_index(&self, index: u32) -> f64 {
        use timsrust::converters::ConvertableDomain;
        self.0.convert(index)
    }

    fn parameters(&self) -> Vec<f64> {
        self.0
            .as_param()
            .value()
            .as_slice()
            .iter()
            .map(|v| v.to_f64().unwrap())
            .collect()
    }

    fn from_param(parameters: &Param) -> Option<Self>
    where
        Self: Sized,
    {
        let v = parameters.as_slice();
        let mut it = v.iter();
        let c0 = it.next()?.to_f64().ok()?;
        let beta = it.next()?.to_f64().ok()?;
        let c2 = it.next()?.to_f64().ok()?;
        let c3 = it.next()?.to_f64().ok()?;
        let c4 = it.next()?.to_f64().ok()?;
        let digitizer_timebase = it.next()?.to_f64().ok()?;
        let digitizer_delay = it.next()?.to_f64().ok()?;
        Some(Self(mzdata::io::tdf::MzCalibrationModel2::new(
            2,
            c0,
            beta,
            c2,
            c3,
            c4,
            digitizer_timebase,
            digitizer_delay,
        )))
    }

    fn from_parameters(grid_type: CURIE, parameters: &[f64]) -> Option<Self>
    where
        Self: Sized,
    {
        if parameters.len() != 7 || (grid_type != Self::ACCESSION && grid_type != Self::LEGACY_ACCESSION) {
            return None;
        }
        Some(Self::new(MzCalibrationModel2::new(
            2,
            parameters[0],
            parameters[1],
            parameters[2],
            parameters[3],
            parameters[4],
            parameters[5],
            parameters[6],
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimsTofTimsLinearGrid2(mzdata::io::tdf::TimsCalibrationModel2);

impl Eq for TimsTofTimsLinearGrid2 {}

impl PartialOrd for TimsTofTimsLinearGrid2 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimsTofTimsLinearGrid2 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.c6.total_cmp(&other.0.c6).then(
            self.0.c7.total_cmp(&other.0.c7).then(
                self.0
                    .offset
                    .total_cmp(&other.0.offset)
                    .then(self.0.slope.total_cmp(&other.0.slope)),
            ),
        )
    }
}

impl From<mzdata::io::tdf::TimsCalibrationModel2> for TimsTofTimsLinearGrid2 {
    fn from(value: mzdata::io::tdf::TimsCalibrationModel2) -> Self {
        Self::new(value)
    }
}

impl TimsTofTimsLinearGrid2 {
    /// `MS:1004030` rustims-approximated Bruker timsTOF ion mobility grid model 2 parameters (PSI-MS
    /// 4.2.10+), `1/K0 = 1/(c6 + c7/(a*i + b))` encoded `[c6, c7, b, a]`: `offset` is `b`, `slope` `a`.
    pub const ACCESSION: CURIE = curie!(MS:1004030);
    /// DELIBERATE DEVIATION: the pre-assignment placeholder (archives through 0.18.0, mzdata's
    /// `as_param`); same parameters, read but never written.
    pub const LEGACY_ACCESSION: CURIE = curie!(MS:9999001);

    pub fn from_param(param: &Param) -> Option<Self> {
        let v = param.as_slice();
        let mut it = v.iter();
        let c6 = it.next()?.to_f64().ok()?;
        let c7 = it.next()?.to_f64().ok()?;
        let offset = it.next()?.to_f64().ok()?;
        let slope = it.next()?.to_f64().ok()?;
        Some(Self(mzdata::io::tdf::TimsCalibrationModel2::new(
            c6, c7, offset, slope,
        )))
    }

    pub fn new(model: mzdata::io::tdf::TimsCalibrationModel2) -> Self {
        Self(model)
    }
}

impl GridModelLike for TimsTofTimsLinearGrid2 {
    fn grid_type(&self) -> CURIE {
        Self::ACCESSION
    }

    fn to_index(&self, value: f64) -> u32 {
        use timsrust::converters::ConvertableDomain;
        mzdata::io::tdf::clamp_u32(self.0.invert(value))
    }

    fn from_index(&self, index: u32) -> f64 {
        use timsrust::converters::ConvertableDomain;
        self.0.convert(index)
    }

    fn parameters(&self) -> Vec<f64> {
        vec![self.0.c6, self.0.c7, self.0.offset, self.0.slope]
    }

    fn from_param(param: &Param) -> Option<Self> {
        Self::from_param(param)
    }

    fn from_parameters(grid_type: CURIE, parameters: &[f64]) -> Option<Self>
    where
        Self: Sized,
    {
        if parameters.len() != 4 || (grid_type != Self::ACCESSION && grid_type != Self::LEGACY_ACCESSION) {
            return None;
        }
        Some(Self::new(TimsCalibrationModel2::new(
            parameters[0],
            parameters[1],
            parameters[2],
            parameters[3],
        )))
    }
}

impl From<TimsTofTimsLinearGrid2> for GridEncoding {
    fn from(v: TimsTofTimsLinearGrid2) -> Self {
        Self::TimsTofTims2(v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Eq)]
pub enum GridEncoding {
    Linear(LinearGrid),
    SquareRootLinear(SquareRootLinearGrid),
    TimsTofTims2(TimsTofTimsLinearGrid2),
    TimsTofMzGrid2(TimsTofMzGrid2),
}

impl From<TimsTofMzGrid2> for GridEncoding {
    fn from(v: TimsTofMzGrid2) -> Self {
        Self::TimsTofMzGrid2(v)
    }
}

impl Hash for GridEncoding {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        core::mem::discriminant(self).hash(state);
        self.grid_type().hash(state);
        for val in self.parameters() {
            (val as i64).hash(state);
        }
    }
}

impl From<LinearGrid> for GridEncoding {
    fn from(v: LinearGrid) -> Self {
        Self::Linear(v)
    }
}

impl From<SquareRootLinearGrid> for GridEncoding {
    fn from(v: SquareRootLinearGrid) -> Self {
        Self::SquareRootLinear(v)
    }
}

macro_rules! grid_dp {
    ($d:ident, $r:ident, $e:expr) => {
        match $d {
            GridEncoding::Linear($r) => $e,
            GridEncoding::SquareRootLinear($r) => $e,
            GridEncoding::TimsTofTims2($r) => $e,
            GridEncoding::TimsTofMzGrid2($r) => $e,
        }
    };
}

impl GridModelLike for GridEncoding {
    fn grid_type(&self) -> CURIE {
        grid_dp!(self, grid, grid.grid_type())
    }

    fn to_index(&self, value: f64) -> u32 {
        grid_dp!(self, grid, grid.to_index(value))
    }

    fn from_index(&self, index: u32) -> f64 {
        grid_dp!(self, grid, grid.from_index(index))
    }

    fn parameters(&self) -> Vec<f64> {
        grid_dp!(self, grid, grid.parameters())
    }

    fn from_param(parameters: &Param) -> Option<Self>
    where
        Self: Sized,
    {
        match parameters.curie()? {
            LinearGrid::ACCESSION => LinearGrid::from_param(parameters).map(Self::from),
            SquareRootLinearGrid::ACCESSION => {
                SquareRootLinearGrid::from_param(parameters).map(Self::from)
            }
            TimsTofTimsLinearGrid2::ACCESSION | TimsTofTimsLinearGrid2::LEGACY_ACCESSION => {
                TimsTofTimsLinearGrid2::from_param(parameters).map(Self::from)
            }
            TimsTofMzGrid2::ACCESSION | TimsTofMzGrid2::LEGACY_ACCESSION => {
                TimsTofMzGrid2::from_param(parameters).map(Self::from)
            }
            _ => None,
        }
    }

    fn to_index_vector<const N: usize>(&self, value: &[f64; N]) -> [u32; N] {
        grid_dp!(self, grid, grid.to_index_vector::<N>(value))
    }

    fn from_index_vector<const N: usize>(&self, index: &[u32; N]) -> [f64; N] {
        grid_dp!(self, grid, grid.from_index_vector::<N>(index))
    }

    fn error(&self, values: &[f64], ppm: bool) -> Vec<f64> {
        grid_dp!(self, grid, grid.error(values, ppm))
    }

    fn from_parameters(grid_type: CURIE, parameters: &[f64]) -> Option<Self>
    where
        Self: Sized,
    {
        match grid_type {
            LinearGrid::ACCESSION => {
                LinearGrid::from_parameters(grid_type, parameters).map(Self::from)
            }
            SquareRootLinearGrid::ACCESSION => {
                SquareRootLinearGrid::from_parameters(grid_type, parameters).map(Self::from)
            }
            TimsTofTimsLinearGrid2::ACCESSION | TimsTofTimsLinearGrid2::LEGACY_ACCESSION => {
                TimsTofTimsLinearGrid2::from_parameters(grid_type, parameters).map(Self::from)
            }
            TimsTofMzGrid2::ACCESSION | TimsTofMzGrid2::LEGACY_ACCESSION => {
                TimsTofMzGrid2::from_parameters(grid_type, parameters).map(Self::from)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct GridPolicy {
    /// The kind of array this applies to
    pub array_type: ArrayType,
    /// Fall back to [`SquareRootLinearGrid`] instead of [`LinearGrid`]
    pub fallback_square_root_linear: bool,
    /// The maximum error to tolerate when using a fitted grid
    pub maximum_error_tolerance: Option<Tolerance>,
    #[serde(skip)]
    pub current_grid: Option<GridEncoding>,
}

impl GridPolicy {
    pub const fn new(
        array_type: ArrayType,
        fallback_square_root_linear: bool,
        maximum_error_tolerance: Option<Tolerance>,
    ) -> Self {
        Self {
            array_type,
            fallback_square_root_linear,
            maximum_error_tolerance,
            current_grid: None,
        }
    }

    pub const fn quadratic(
        array_type: ArrayType,
        maximum_error_tolerance: Option<Tolerance>,
    ) -> Self {
        Self {
            array_type,
            fallback_square_root_linear: true,
            maximum_error_tolerance,
            current_grid: None,
        }
    }

    pub const fn linear(array_type: ArrayType, maximum_error_tolerance: Option<Tolerance>) -> Self {
        Self {
            array_type,
            fallback_square_root_linear: false,
            maximum_error_tolerance,
            current_grid: None,
        }
    }

    pub fn find_grid_model_param<P: ParamDescribed>(p: &P) -> Option<GridEncoding> {
        p.params()
            .iter()
            .find_map(|par| GridEncoding::from_param(par))
    }

    pub fn minmax(values: &[f64]) -> Option<(f64, f64)> {
        if values.is_empty() {
            return None;
        }
        Some(
            values
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), v| {
                    (min.min(*v), max.max(*v))
                }),
        )
    }

    fn padding(low: f64, high: f64) -> f64 {
        ((high - low) * 0.05).min(5.0).max(0.0)
    }

    pub fn model_from_array_map(
        &self,
        arrays: &BinaryArrayMap,
        scale: Option<f64>,
    ) -> Option<GridEncoding> {
        arrays.get(&self.array_type).and_then(|v| {
            if let Some(model) = Self::find_grid_model_param(v) {
                return Some(model);
            }
            let v = v.to_f64().ok()?;
            // DELIBERATE DEVIATION: an empty array has no range and gets no model, as
            // `model_from_peaks` gives an empty peak list none. Upstream unwraps here, so one empty
            // spectrum on a grid lane (a native SciEX run keeps them) aborted the conversion.
            let (low, high) = Self::minmax(&v)?;
            let pad = Self::padding(low, high);
            self.model_from(&v, (low - pad).max(0.0), high + pad, scale)
        })
    }

    pub fn model_from_peaks<
        C: CentroidLike + BuildArrayMapFrom,
        D: DeconvolutedCentroidLike + BuildArrayMapFrom,
    >(
        &self,
        peaks: mzdata::spectrum::RefPeakDataLevel<'_, C, D>,
        scale: Option<f64>,
    ) -> Option<GridEncoding> {
        if peaks.is_empty() {
            return None;
        }
        match peaks {
            mzdata::spectrum::RefPeakDataLevel::Missing
            | mzdata::spectrum::RefPeakDataLevel::RawData(_) => None,
            mzdata::spectrum::RefPeakDataLevel::Centroid(peak_set_vec) => {
                if self.array_type == ArrayType::MZArray {
                    let mzs: Vec<_> = peak_set_vec.iter().map(|p| p.mz()).collect();
                    let low = mzs.first().copied().unwrap();
                    let high = mzs.last().copied().unwrap();
                    let pad = Self::padding(low, high);
                    self.model_from(&mzs, (low - pad).max(0.0), high + pad, scale)
                } else {
                    let arrays = BuildArrayMapFrom::as_arrays(peak_set_vec.as_slice());
                    self.model_from_array_map(&arrays, scale)
                }
            }
            mzdata::spectrum::RefPeakDataLevel::Deconvoluted(peak_set_vec) => {
                if self.array_type == ArrayType::MZArray {
                    let mzs: Vec<_> = peak_set_vec
                        .iter()
                        .map(|p| mzdata::utils::mass_charge_ratio(p.neutral_mass(), p.charge()))
                        .collect();
                    let (low, high) = Self::minmax(&mzs).unwrap();
                    let pad = Self::padding(low, high);
                    self.model_from(&mzs, (low - pad).max(0.0), high + pad, scale)
                } else {
                    let arrays = BuildArrayMapFrom::as_arrays(peak_set_vec.as_slice());
                    self.model_from_array_map(&arrays, scale)
                }
            }
        }
    }

    fn max_fit_error(model: &impl GridModelLike, array: &[f64], tolerance: Tolerance) -> (bool, f64) {
        let (relative, limit) = match tolerance {
            Tolerance::PPM(limit) => (true, limit),
            Tolerance::Da(limit) => (false, limit),
        };
        // Match the encoder and decoder's scalar rounding, including near bin boundaries.
        let max_error = array.iter().fold(0.0_f64, |max, &value| {
            let error = (value - model.from_index(model.to_index(value))).abs();
            let error = if relative && error != 0.0 {
                error / value.abs() * 1.0e6
            } else {
                error
            };
            if error.is_finite() { max.max(error) } else { f64::INFINITY }
        });
        (max_error.is_finite() && max_error <= limit, max_error)
    }

    fn fit_model(&self, array: &[f64], low: f64, high: f64, scale: Option<f64>, fallback_square_root_linear: bool) -> Option<GridEncoding> {
        if array.is_empty() {
            return None;
        }
        let model: GridEncoding = if fallback_square_root_linear {
            SquareRootLinearGrid::fit(array, low, high, scale.unwrap_or(1.0))?.into()
        } else {
            LinearGrid::fit(array, low, high, scale.unwrap_or(1.0))?.into()
        };

        if let Some(thresh) = self.maximum_error_tolerance {
            let (passes, max_err) = Self::max_fit_error(&model, array, thresh);
            if passes {
                Some(model)
            } else {
                log::trace!(
                    "Failed to construct satisfactory {} model from {low} to {high} over {} points with scale {scale:?}, error was {max_err}",
                    if fallback_square_root_linear { "square root linear" } else { "linear" },
                    array.len()
                );
                if fallback_square_root_linear {
                    if let Some(scale) = scale {
                        if !(0.0..=1.0).contains(&(scale * 1.5)) || scale * 1.5 <= scale {
                            self.fit_model(array, low, high, None, false)
                        }
                        else {
                            self.fit_model(array, low, high, Some((scale * 1.5).min(1.0)), true)
                        }
                    } else {
                        self.fit_model(array, low, high, scale, false)
                    }
                } else {
                    None
                }
            }
        } else {
            Some(model)
        }
    }

    fn fit_model_uniform(&self, array: &[f64], scale: Option<f64>) -> Option<GridEncoding> {
        let model = LinearGrid::fit_uniform(array, scale)?;

        if let Some(thresh) = self.maximum_error_tolerance {
            let (passes, max_err) = Self::max_fit_error(&model, array, thresh);
            log::trace!("Uniform grid model had error {max_err} with spacing {} and offset {}", model.slope, model.intercept);
            passes.then(|| model.into())
        } else {
            Some(model.into())
        }
    }

    pub fn model_from(
        &self,
        array: &[f64],
        low: f64,
        high: f64,
        scale: Option<f64>,
    ) -> Option<GridEncoding> {
        if self.maximum_error_tolerance.is_some() {
            if let Some(model) = self.fit_model_uniform(array, scale) {
                return Some(model)
            }
        }
        self.fit_model(array, low, high, scale, self.fallback_square_root_linear)
    }

    pub fn current_grid(&self) -> Option<&GridEncoding> {
        self.current_grid.as_ref()
    }

    pub fn set_current_grid(&mut self, current_grid: Option<GridEncoding>) {
        self.current_grid = current_grid;
    }
}

pub type GridPolicyTable = HashMap<ArrayType, GridPolicy>;

pub(crate) trait GridPolicyTableMethods {
    fn has_grid_for(&self, array_type: &ArrayType) -> bool;
    fn get(&self, array_type: &ArrayType) -> Option<&GridPolicy>;
    fn get_grid(&self, array_type: &ArrayType) -> Option<&GridEncoding> {
        self.get(array_type)?.current_grid()
    }
}


impl GridPolicyTableMethods for GridPolicyTable {
    fn has_grid_for(&self, array_type: &ArrayType) -> bool {
        self.get(&array_type).is_some_and(|a| a.current_grid.is_some())
    }

    fn get(&self, array_type: &ArrayType) -> Option<&GridPolicy> {
        self.get(array_type)
    }
}

impl<'a> GridPolicyTableMethods for Option<&'a GridPolicyTable> {
    fn has_grid_for(&self, array_type: &ArrayType) -> bool {
        self.as_ref().is_some_and(|v| v.has_grid_for(array_type))
    }

    fn get(&self, array_type: &ArrayType) -> Option<&GridPolicy> {
        self.as_ref()?.get(array_type)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use mzdata::{self, prelude::*};
    use std::io;

    #[test]
    fn grid_fit_applies_tolerance_to_the_magnitude_of_the_round_trip_error() {
        let grid = LinearGrid::new(100.0, 1.0, 1.0);
        for tolerance in [Tolerance::Da(0.5), Tolerance::PPM(4000.0)] {
            let (passes, error) = GridPolicy::max_fit_error(&grid, &[100.6], tolerance);
            assert!(passes, "{tolerance:?}: {error}");
        }
        for tolerance in [Tolerance::Da(0.3), Tolerance::PPM(3000.0)] {
            let (passes, error) = GridPolicy::max_fit_error(&grid, &[100.6], tolerance);
            assert!(!passes, "{tolerance:?}: {error}");
        }
    }

    #[test]
    fn test_load_from_tdf() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("test/data/diaPASEF.d")?;
        match &mut reader {
            mzdata::io::MZReaderType::BrukerTDF(reader) => {
                reader.set_export_models_as_params(true);
            }
            _ => panic!("Not a Bruker TDF"),
        }

        let spectrum = reader.get_spectrum_by_index(0).unwrap();
        let arrays = spectrum.raw_arrays().unwrap();

        let mz_grid =
            GridPolicy::find_grid_model_param(arrays.get(&ArrayType::MZArray).unwrap()).unwrap();
        let im_grid = GridPolicy::find_grid_model_param(
            arrays
                .get(&ArrayType::MeanInverseReducedIonMobilityArray)
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(mz_grid, GridEncoding::TimsTofMzGrid2(_)));
        assert!(matches!(im_grid, GridEncoding::TimsTofTims2(_)));

        let dup =
            GridEncoding::from_parameters(mz_grid.grid_type(), &mz_grid.parameters()).unwrap();
        assert_eq!(mz_grid, dup);

        let dup =
            GridEncoding::from_parameters(im_grid.grid_type(), &im_grid.parameters()).unwrap();
        assert_eq!(im_grid, dup);

        for (i, j) in im_grid.parameters().into_iter().zip(dup.parameters()) {
            assert_eq!(i, j);
        }
        Ok(())
    }
}
