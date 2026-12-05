use arrow::{
    array::{
        Array, ArrayRef, AsArray, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array,
        LargeStringArray, StringArray, StructArray, UInt8Array, UInt32Array,
    },
    buffer::NullBuffer,
    datatypes::{
        DataType, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt32Type,
        UInt64Type,
    },
};

use mzdata::{
    curie,
    meta::SpectrumType,
    params::{CURIE, ControlledVocabulary, Unit, ParamBuilder as MemParamBuilder},
    prelude::*,
    spectrum::{
        ArrayType, BinaryDataArrayType, ChromatogramDescription, ChromatogramType, DataArray,
        Precursor, ScanEvent, ScanPolarity, ScanWindow, SelectedIon, SpectrumDescription,
        bindata::BinaryCompressionType,
    },
};

use crate::param::{MetadataColumn, MetadataMapping};

pub struct ParameterVisitor<'a> {
    root: &'a StructArray,
    destination: Vec<mzdata::Param>,
}

impl<'a> ParameterVisitor<'a> {
    pub fn new(root: &'a StructArray) -> Self {
        Self {
            root,
            destination: Vec::new(),
        }
    }

    pub fn build(mut self) -> Vec<mzdata::Param> {
        let n = self.root.len();
        self.destination.resize(n, Default::default());

        if let Some(name) = self.root.column_by_name("name") {
            if let Some(arr) = name.as_string_opt::<i64>() {
                for (i, v) in arr.iter().enumerate() {
                    if let Some(v) = v {
                        self.destination[i].name = v.to_string();
                    }
                }
            } else if let Some(arr) = name.as_string_opt::<i32>() {
                for (i, v) in arr.iter().enumerate() {
                    if let Some(v) = v {
                        self.destination[i].name = v.to_string();
                    }
                }
            } else {
                panic!("Unsupported data type {:?}", name.data_type());
            }
        }
        if let Some(curie) = self
            .root
            .column_by_name("curie")
            .or_else(|| self.root.column_by_name("accession"))
        {
            let arr = AnyCURIEArray::try_from(curie).unwrap();
            for i in 0..n {
                if let Some(v) = arr.value(i) {
                    let d = &mut self.destination[i];
                    d.accession = Some(v.accession);
                    d.controlled_vocabulary = Some(v.controlled_vocabulary);
                }
            }
        }
        if let Some(unit) = self.root.column_by_name("unit") {
            let arr = UnitArray::from(unit);
            for i in 0..n {
                self.destination[i].unit = arr.value(i);
            }
        }
        let accession = self.root.column_by_name("accession").or_else(|| self.root.column_by_name("curie"));
        let unit = self.root.column_by_name("unit");
        for (row, param) in self.destination.iter_mut().enumerate() {
            fn text(col: Option<&ArrayRef>, row: usize) -> Option<&str> {
                let col = col?;
                if col.is_null(row) {
                    return None;
                }
                col.as_string_opt::<i32>().map(|arr| arr.value(row))
                    .or_else(|| col.as_string_opt::<i64>().map(|arr| arr.value(row)))
            }
            let (accession, unit) = (text(accession, row), text(unit, row));
            if crate::param::LiteralCvParam::unsupported(accession, unit) {
                let literal = crate::param::LiteralCvParam {
                    name: std::mem::take(&mut param.name),
                    accession: accession.map(str::to_owned),
                    unit: unit.map(str::to_owned),
                };
                param.name = literal.encode_name();
                param.accession = None;
                param.controlled_vocabulary = None;
                param.unit = Unit::Unknown;
            }
        }
        if let Some(values) = self.root.column_by_name("value") {
            let (fields, columns) = values.as_struct().flatten();
            let values = StructArray::new(fields, columns, None);
            if let Some(ints) = values.column_by_name("integer") {
                if ints.null_count() != n {
                    let ints = ints.as_primitive::<Int64Type>();
                    for i in 0..n {
                        if ints.is_valid(i) {
                            self.destination[i].value = mzdata::params::Value::Int(ints.value(i));
                        }
                    }
                }
            }
            if let Some(ints) = values.column_by_name("float") {
                if ints.null_count() != n {
                    let ints = ints.as_primitive::<Float64Type>();
                    for i in 0..n {
                        if ints.is_valid(i) {
                            self.destination[i].value = mzdata::params::Value::Float(ints.value(i));
                        }
                    }
                }
            }
            if let Some(ints) = values.column_by_name("string") {
                if ints.null_count() != n {
                    if let Some(ints) = ints.as_string_opt::<i64>() {
                        for i in 0..n {
                            if ints.is_valid(i) {
                                self.destination[i].value =
                                    mzdata::params::Value::String(ints.value(i).to_string());
                            }
                        }
                    } else if let Some(ints) = ints.as_string_opt::<i32>() {
                        for i in 0..n {
                            if ints.is_valid(i) {
                                self.destination[i].value =
                                    mzdata::params::Value::String(ints.value(i).to_string());
                            }
                        }
                    } else {
                        panic!("Unsupported data type {:?}", ints.data_type());
                    }
                }
            }
            if let Some(ints) = values.column_by_name("boolean") {
                if ints.null_count() != n {
                    let ints = ints.as_boolean();
                    for i in 0..n {
                        if ints.is_valid(i) {
                            self.destination[i].value =
                                mzdata::params::Value::Boolean(ints.value(i));
                        }
                    }
                }
            }
        }
        if self.root.null_count() > 0 {
            self.destination = self.destination
                .into_iter()
                .enumerate()
                .filter_map(|(i, param)| self.root.is_valid(i).then_some(param))
                .collect();
        }
        self.destination
    }
}

pub struct MzSpectrumVisitor<'a> {
    pub(crate) descriptions: &'a mut [SpectrumDescription],
    pub(crate) metadata_map: &'a MetadataMapping,
    pub(crate) base_offset: usize,
    pub(crate) offsets: Vec<usize>,
}

macro_rules! extract_unit {
    ($metacol:ident, $array:ident) => {{
        let units: UnitCollection<'_> = match &$metacol.unit {
            crate::param::PathOrCURIE::Path(items) => {
                if let Some(val) = $array.column_by_name(items.last().unwrap()) {
                    UnitCollection::series(val)
                } else {
                    log::error!("The path {} did not exist", items.join("."));
                    UnitCollection::unknown()
                }
            }
            crate::param::PathOrCURIE::CURIE(curie) => {
                UnitCollection::singular(Unit::from_curie(&(*curie).into()))
            }
            crate::param::PathOrCURIE::None => UnitCollection::unknown(),
        };
        units
    }};
}

macro_rules! visit_source_index {
    ($self:ident, $spec_arr:ident, $index:ident) => {
        let arr = $spec_arr.column($index).as_primitive::<UInt64Type>();
        let mut offsets = Vec::with_capacity($self.descriptions.len());
        let mut j = 0;
        for (i, descr) in $self.descriptions.iter_mut().enumerate() {
            while arr.is_null($self.base_offset + i + j) {
                j += 1;
            }
            let val = arr.value($self.base_offset + i + j);
            offsets.push($self.base_offset + i + j);
            *descr.source_index_mut() = val;
        }
        $self.offsets = offsets
    };
}

impl<'a> VisitorBuilderBase<'a, SpectrumDescription> for MzSpectrumVisitor<'a> {
    fn iter_instances(&mut self) -> OffsetCollection<'_, SpectrumDescription> {
        OffsetCollection::new(self.descriptions, &self.offsets)
    }

    fn metadata_map(&self) -> &'a MetadataMapping {
        self.metadata_map
    }
}

impl<'a> MzSpectrumVisitor<'a> {
    pub fn new(
        descriptions: &'a mut [SpectrumDescription],
        metadata_map: &'a MetadataMapping,
        base_offset: usize,
    ) -> Self {
        Self {
            descriptions,
            metadata_map,
            base_offset,
            offsets: Vec::new(),
        }
    }

    fn visit_index(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index).as_primitive::<UInt64Type>();
        let mut offsets = Vec::with_capacity(self.descriptions.len());
        let mut j = 0;
        for (i, descr) in self.descriptions.iter_mut().enumerate() {
            while arr.is_null(self.base_offset + i + j) {
                j += 1;
            }
            let val = arr.value(self.base_offset + i + j);
            offsets.push(self.base_offset + i + j);
            descr.index = val as usize;
        }
        self.offsets = offsets
    }

    fn visit_id(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if let Some(arr) = arr.as_string_opt::<i64>() {
            for (i, descr) in self.iter_instances() {
                let val = arr.value(i);
                descr.id = val.to_string();
            }
        } else if let Some(arr) = arr.as_string_opt::<i32>() {
            for (i, descr) in self.iter_instances() {
                let val = arr.value(i);
                descr.id = val.to_string();
            }
        } else {
            panic!("Unsupported data type: {:?}", arr.data_type());
        }
    }

    fn visit_ms_level(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);

        macro_rules! process {
            ($arr:expr) => {
                for (i, descr) in self.iter_instances() {
                    if arr.is_null(i) {
                        continue;
                    };
                    let ms_level_val = $arr.value(i);
                    descr.ms_level = ms_level_val as u8;
                }
                return
            };
        }

        if let Some(arr) = arr.as_primitive_opt::<UInt8Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt8Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt32Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt64Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int8Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int64Type>() {
            process!(arr);
        }
    }

    fn visit_polarity(&mut self, spec_arr: &StructArray, index: usize) {
        let polarity_arr = spec_arr.column(index);
        macro_rules! downcast_run {
            ($($tp:ty)+) => {
                $(
                    if let Some(array) = polarity_arr.as_primitive_opt::<$tp>() {
                        for (i, descr) in self
                            .offsets
                            .iter()
                            .copied()
                            .zip(self.descriptions.iter_mut())
                        {
                            if array.is_null(i) {
                                descr.polarity = ScanPolarity::Unknown;
                                continue;
                            }
                            let polarity_val = array.value(i);
                            match polarity_val {
                                1 => descr.polarity = ScanPolarity::Positive,
                                -1 => descr.polarity = ScanPolarity::Negative,
                                _ => {
                                    descr.polarity = ScanPolarity::Unknown;
                                }
                            }
                        }
                        return;
                    }
                )+
            };
        }

        downcast_run!(
            Int8Type
            Int16Type
            Int32Type
            Int64Type
        );
    }

    fn visit_mz_signal_continuity(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);

        for (i, descr) in self.iter_instances() {
            let Some(term) = term_or_literal(arr, i) else {
                continue;
            };
            descr.signal_continuity = match term {
                Ok(curie!(MS:1000525)) => mzdata::spectrum::SignalContinuity::Unknown,
                Ok(curie!(MS:1000127)) => mzdata::spectrum::SignalContinuity::Centroid,
                Ok(curie!(MS:1000128)) => mzdata::spectrum::SignalContinuity::Profile,
                term => {
                    add_unmapped_term(descr, term);
                    continue;
                }
            };
        }
    }

    fn visit_spectrum_type(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);

        for (i, descr) in self.iter_instances() {
            let Some(term) = term_or_literal(arr, i) else {
                continue;
            };
            // Only MS accessions name spectrum types; another namespace's number is a different term.
            let spec_type = term.as_ref().ok()
                .filter(|v| v.controlled_vocabulary == ControlledVocabulary::MS)
                .and_then(|v| SpectrumType::from_accession(v.accession));
            if let Some(spec_type) = spec_type {
                // Replaces any spectrum type term already present instead of adding a second one.
                descr.set_spectrum_type(spec_type);
            } else {
                add_unmapped_term(descr, term);
            }
        }
    }

    fn visit_lowest_mz(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }

        macro_rules! pack {
            ($arr:ident) => {
                for (i, descr) in self.iter_instances()
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let p = mzdata::Param::builder()
                        .curie(mzdata::curie!(MS:1000528))
                        .name("lowest observed m/z")
                        .unit(Unit::MZ)
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }

        if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else {
            unimplemented!("{:?} for lowest m/z", arr.data_type())
        }
    }

    fn visit_highest_mz(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        macro_rules! pack {
            ($arr:ident) => {
                for (i, descr) in self.iter_instances()
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let p = mzdata::Param::builder()
                        .curie(mzdata::curie!(MS:1000527))
                        .name("highest observed m/z")
                        .unit(Unit::MZ)
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }

        if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else {
            unimplemented!("{:?} for lowest m/z", arr.data_type())
        }
    }

    fn visit_base_peak_mz(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }

        macro_rules! pack {
            ($arr:ident) => {
                for (i, descr) in self.iter_instances()
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let p = mzdata::Param::builder()
                        .curie(mzdata::curie!(MS:1000504))
                        .name("base peak m/z")
                        .unit(Unit::MZ)
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }

        if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else {
            unimplemented!("{:?} for lowest m/z", arr.data_type())
        }
    }

    fn visit_base_peak_intensity(
        &mut self,
        spec_arr: &StructArray,
        index: usize,
        metacol: &MetadataColumn,
    ) {
        let unit = extract_unit!(metacol, spec_arr);

        macro_rules! extract {
            ($arr:expr) => {
                for (i, descr) in self.offsets.iter().copied().zip(self.descriptions.iter_mut()) {
                    if $arr.is_null(i) { continue };
                    let p = mzdata::Param::builder()
                        .curie(mzdata::curie!(MS:1000505))
                        .name("base peak intensity")
                        .unit(unit.value(i))
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }

        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            extract!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            extract!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            extract!(arr);
        } else {
            unimplemented!("{:?} not supported for {metacol:?}", arr.data_type())
        }
    }

    fn visit_total_ion_current(
        &mut self,
        spec_arr: &StructArray,
        index: usize,
        metacol: &MetadataColumn,
    ) {
        let unit = extract_unit!(metacol, spec_arr);
        macro_rules! extract {
            ($arr:expr) => {
                for (i, descr) in self.offsets.iter().copied().zip(self.descriptions.iter_mut()) {
                    if $arr.is_null(i) { continue };
                    let p = mzdata::Param::builder()
                        .curie(mzdata::curie!(MS:1000285))
                        .name("total ion current")
                        .unit(unit.value(i))
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }

        let arr = spec_arr.column(index);

        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            extract!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            extract!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            extract!(arr);
        } else {
            unimplemented!("{:?} not supported for {metacol:?}", arr.data_type())
        }
    }

    pub fn visit(&mut self, spec_arr: &StructArray) -> usize {
        let names = spec_arr.column_names();
        let mut visited = vec![false; spec_arr.num_columns()];

        // Must visit the index first, to infer null spacing
        if let Some(i) = names.iter().position(|v| *v == "index") {
            self.visit_index(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Spectrum arrays did not contain \"index\" column");
            panic!("Spectrum arrays did not contain \"index\" column: {names:?}");
        }

        if let Some(i) = names.iter().position(|v| *v == "id") {
            self.visit_id(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Spectrum arrays did not contain \"id\" column");
        }
        const SKIP_PARAMS: [CURIE; 6] = [
            curie!(MS:1000505),
            curie!(MS:1000504),
            curie!(MS:1000257),
            curie!(MS:1000285),
            curie!(MS:1000527),
            curie!(MS:1000528),
        ];

        for (_, (index, colname)) in visited
            .iter()
            .copied()
            .zip(names.into_iter().enumerate())
            .filter(|(seen, _)| !seen)
        {
            log::trace!("Visiting spectrum {colname} ({index})");

            if let Some(colspec) = self.metadata_map().traverse::<&str>(&[], colname) {
                if let Some(accession) = colspec.accession {
                    match accession {
                        curie!(MS:1000511) => self.visit_ms_level(spec_arr, index),
                        curie!(MS:1000465) => self.visit_polarity(spec_arr, index),
                        curie!(MS:1000525) => self.visit_mz_signal_continuity(spec_arr, index),
                        curie!(MS:1000559) => self.visit_spectrum_type(spec_arr, index),
                        curie!(MS:1000528) => self.visit_lowest_mz(spec_arr, index),
                        curie!(MS:1000527) => self.visit_highest_mz(spec_arr, index),
                        curie!(MS:1000504) => self.visit_base_peak_mz(spec_arr, index),
                        curie!(MS:1000505) => {
                            self.visit_base_peak_intensity(spec_arr, index, colspec)
                        }
                        curie!(MS:1000285) => {
                            self.visit_total_ion_current(spec_arr, index, colspec)
                        }
                        // Array decoding consumes the spacing model and stored counts.
                        curie!(MS:1003821) | curie!(MS:1003060) | curie!(MS:1003059) => {}
                        _ => self.visit_as_param(spec_arr, index, Some(colspec), None),
                    }
                } else {
                    self.visit_as_param(spec_arr, index, Some(colspec), None);
                }
            } else {
                match colname {
                    "time"
                    | "auxiliary_arrays"
                    | "number_of_auxiliary_arrays"
                    | "mz_delta_model"
                    | "polynomial_delta_coordinate_interpolation"
                    | "polynomial_delta_coordinate_interpolation_parameters" => {}
                    "polarity" | "scan_polarity" => self.visit_polarity(spec_arr, index),
                    "spectrum_type" => self.visit_spectrum_type(spec_arr, index),
                    "mz_signal_continuity" | "spectrum_representation" => self.visit_mz_signal_continuity(spec_arr, index),
                    "ms_level" => self.visit_ms_level(spec_arr, index),
                    "lowest_observed_mz" => self.visit_lowest_mz(spec_arr, index),
                    "highest_observed_mz" => self.visit_highest_mz(spec_arr, index),
                    "number_of_data_points" | "number_of_peaks" => {}
                    "base_peak_mz" => self.visit_base_peak_mz(spec_arr, index),
                    "base_peak_intensity" => self.visit_base_peak_intensity(
                        spec_arr,
                        index,
                        &MetadataColumn::named("", Unit::DetectorCounts),
                    ),
                    "total_ion_current" => {
                        self.visit_total_ion_current(
                            spec_arr,
                            index,
                            &MetadataColumn::named("", Unit::DetectorCounts),
                        );
                    }
                    "parameters" => {
                        self.visit_parameters(spec_arr, &SKIP_PARAMS);
                    }
                    "data_processing_ref" | "data_processing_id" => self.visit_processing_id(spec_arr, index),
                    _ => {
                        log::trace!("Visited unspecified column {colname}");
                        // let metacol = MetadataColumn::new(
                        //     colname.to_string(),
                        //     vec![colname.to_string()],
                        //     None,
                        // );
                        self.visit_as_param(spec_arr, index, None, Some(&colname));
                    }
                }
            }
        }

        self.offsets.len()
    }
}

pub struct CURIEStrArray<'a>(&'a StringArray);

impl<'a> From<&'a StringArray> for CURIEStrArray<'a> {
    fn from(value: &'a StringArray) -> Self {
        Self(value)
    }
}

impl<'a> CURIEStrArray<'a> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline(always)]
    pub fn is_null(&self, index: usize) -> bool {
        self.0.is_null(index)
    }

    #[inline(always)]
    pub fn value(&self, index: usize) -> Option<CURIE> {
        if self.is_null(index) {
            None
        } else {
            // `parse_curie`, not `parse()`: mzdata cannot parse the converter-owned `MZP:`
            // prefix, so an archive carrying one would panic the reader on `unwrap`.
            crate::param::parse_curie(self.0.value(index)).ok()
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<CURIE>> {
        self.0.iter().map(|v| v.and_then(|v| crate::param::parse_curie(v).ok()))
    }
}

pub struct LargeCURIEStrArray<'a>(&'a LargeStringArray);

impl<'a> From<&'a LargeStringArray> for LargeCURIEStrArray<'a> {
    fn from(value: &'a LargeStringArray) -> Self {
        Self(value)
    }
}

impl<'a> LargeCURIEStrArray<'a> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline(always)]
    pub fn is_null(&self, index: usize) -> bool {
        self.0.is_null(index)
    }

    #[inline(always)]
    pub fn value(&self, index: usize) -> Option<CURIE> {
        if self.is_null(index) {
            None
        } else {
            // `parse_curie`, not `parse()`: mzdata cannot parse the converter-owned `MZP:`
            // prefix, so an archive carrying one would panic the reader on `unwrap`.
            crate::param::parse_curie(self.0.value(index)).ok()
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<CURIE>> {
        self.0.iter().map(|v| v.and_then(|v| crate::param::parse_curie(v).ok()))
    }
}

/// A deprecated struct-based encoding. To be removed before
/// first stable release.
pub struct CURIEStructArray<'a> {
    cv_id: &'a UInt8Array,
    accession: &'a UInt32Array,
    null: Option<&'a NullBuffer>,
}

impl<'a> From<&'a StructArray> for CURIEStructArray<'a> {
    fn from(value: &'a StructArray) -> Self {
        Self::from_struct_array(value)
    }
}

impl<'a> CURIEStructArray<'a> {
    fn new(
        cv_id: &'a UInt8Array,
        accession: &'a UInt32Array,
        null: Option<&'a NullBuffer>,
    ) -> Self {
        Self {
            cv_id,
            accession,
            null,
        }
    }

    pub fn len(&self) -> usize {
        self.cv_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cv_id.is_empty()
    }

    pub fn from_struct_array(series: &'a StructArray) -> Self {
        Self::new(
            series.column(0).as_primitive(),
            series.column(1).as_primitive(),
            series.nulls(),
        )
    }

    #[inline(always)]
    pub fn is_null(&self, index: usize) -> bool {
        self.cv_id.is_null(index)
            || self.accession.is_null(index)
            || self.null.is_some_and(|v| v.is_null(index))
    }

    #[inline(always)]
    pub fn value(&self, index: usize) -> Option<CURIE> {
        if self.is_null(index) {
            None
        } else {
            Some(CURIE::new(
                match self.cv_id.value(index) {
                    1 => ControlledVocabulary::MS,
                    2 => ControlledVocabulary::UO,
                    x => panic!("Bad old CV ID {x}"),
                },
                self.accession.value(index),
            ))
        }
    }
}

pub enum AnyCURIEArray<'a> {
    Struct(CURIEStructArray<'a>),
    String(CURIEStrArray<'a>),
    LargeString(LargeCURIEStrArray<'a>),
}

impl<'a> TryFrom<&'a ArrayRef> for AnyCURIEArray<'a> {
    type Error = ();

    fn try_from(value: &'a ArrayRef) -> Result<Self, Self::Error> {
        if let Some(arr) = value.as_struct_opt() {
            Ok(Self::from_struct_array(arr))
        } else {
            if let Some(arr) = value.as_string_opt::<i32>() {
                Ok(Self::String(CURIEStrArray(arr)))
            } else if let Some(arr) = value.as_string_opt::<i64>() {
                Ok(Self::LargeString(LargeCURIEStrArray(arr)))
            } else {
                panic!("Unsupported data type: {:?}", value.data_type());
            }
        }
    }
}

impl<'a> AnyCURIEArray<'a> {
    pub fn from_struct_array(array: &'a StructArray) -> Self {
        Self::Struct(CURIEStructArray::from_struct_array(array))
    }

    pub fn len(&self) -> usize {
        match self {
            AnyCURIEArray::Struct(curiearray) => curiearray.len(),
            AnyCURIEArray::String(curiestr_array) => curiestr_array.len(),
            AnyCURIEArray::LargeString(curiestr_array) => curiestr_array.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn to_vec(&self) -> Vec<CURIE> {
        match self {
            AnyCURIEArray::Struct(curiearray) => {
                let n = curiearray.len();
                let mut acc: Vec<_> = Vec::with_capacity(n);
                for i in 0..n {
                    acc.push(curiearray.value(i).unwrap())
                }
                acc
            }
            AnyCURIEArray::String(curiestr_array) => {
                let n = curiestr_array.len();
                let mut acc: Vec<_> = Vec::with_capacity(n);
                for i in 0..n {
                    acc.push(curiestr_array.value(i).unwrap())
                }
                acc
            }
            AnyCURIEArray::LargeString(curiestr_array) => {
                let n = curiestr_array.len();
                let mut acc: Vec<_> = Vec::with_capacity(n);
                for i in 0..n {
                    acc.push(curiestr_array.value(i).unwrap())
                }
                acc
            }
        }
    }

    #[inline(always)]
    pub fn is_null(&self, index: usize) -> bool {
        match self {
            AnyCURIEArray::Struct(curiearray) => curiearray.is_null(index),
            AnyCURIEArray::String(curiestr_array) => curiestr_array.is_null(index),
            AnyCURIEArray::LargeString(curiestr_array) => curiestr_array.is_null(index),
        }
    }

    #[inline(always)]
    pub fn value(&self, index: usize) -> Option<CURIE> {
        match self {
            AnyCURIEArray::Struct(curiearray) => curiearray.value(index),
            AnyCURIEArray::String(curiestr_array) => curiestr_array.value(index),
            AnyCURIEArray::LargeString(curiestr_array) => curiestr_array.value(index),
        }
    }
}

impl<'a> From<CURIEStructArray<'a>> for AnyCURIEArray<'a> {
    fn from(value: CURIEStructArray<'a>) -> Self {
        Self::Struct(value)
    }
}

impl<'a> From<CURIEStrArray<'a>> for AnyCURIEArray<'a> {
    fn from(value: CURIEStrArray<'a>) -> Self {
        Self::String(value)
    }
}

impl<'a> From<LargeCURIEStrArray<'a>> for AnyCURIEArray<'a> {
    fn from(value: LargeCURIEStrArray<'a>) -> Self {
        Self::LargeString(value)
    }
}

/// Read one row of a CURIE-valued column, keeping the text of a term mzdata cannot represent.
/// Legacy CURIE structs only encode MS and UO, so they always yield a parsed term.
fn term_or_literal(arr: &ArrayRef, index: usize) -> Option<Result<CURIE, String>> {
    if arr.is_null(index) {
        return None;
    }
    let text = if let Some(arr) = arr.as_string_opt::<i32>() {
        arr.value(index)
    } else if let Some(arr) = arr.as_string_opt::<i64>() {
        arr.value(index)
    } else {
        return AnyCURIEArray::try_from(arr).unwrap().value(index).map(Ok);
    };
    Some(crate::param::parse_curie(text).map_err(|_| text.to_string()))
}

/// Keep a term mzdata has no field for as a parameter, so that a rewrite writes it back.
fn add_unmapped_term<T: ParamDescribed>(descr: &mut T, term: Result<CURIE, String>) {
    let present = descr.params().iter().any(|p| match &term {
        Ok(curie) => p.curie() == Some(*curie),
        Err(text) => crate::param::LiteralCvParam::decode_name(&p.name)
            .is_some_and(|literal| literal.accession.as_deref() == Some(text.as_str())),
    });
    if present {
        return;
    }
    let param = match term {
        // VENDORED PATCH (review 2026-12-05): with the vocabulary's name, which the column does not
        // hold; an mzML export wrote `<cvParam accession="MS:1000810" name=""/>` for an ion current
        // chromatogram, a type mzdata's enum does not name.
        Ok(curie) => {
            let name = crate::param::current_cv_name(&curie, "").map(|n| n.into_owned()).unwrap_or_default();
            mzdata::Param::builder().curie(curie).name(name).build()
        }
        Err(text) => {
            let literal = crate::param::LiteralCvParam {
                name: String::new(),
                accession: Some(text),
                unit: None,
            };
            mzdata::Param::builder().name(literal.encode_name()).build()
        }
    };
    descr.add_param(param);
}

pub struct UnitArray<'a>(AnyCURIEArray<'a>);

impl<'a> From<&'a ArrayRef> for UnitArray<'a> {
    fn from(value: &'a ArrayRef) -> Self {
        Self(AnyCURIEArray::try_from(value).unwrap())
    }
}

impl<'a> From<CURIEStructArray<'a>> for UnitArray<'a> {
    fn from(value: CURIEStructArray<'a>) -> Self {
        Self(value.into())
    }
}

impl<'a> From<&'a StructArray> for UnitArray<'a> {
    fn from(value: &'a StructArray) -> Self {
        Self(AnyCURIEArray::from_struct_array(value))
    }
}

impl<'a> UnitArray<'a> {
    pub fn from_struct_array(unit_series: &'a StructArray) -> Self {
        Self(AnyCURIEArray::from_struct_array(unit_series))
    }

    #[inline(always)]
    pub fn value(&self, index: usize) -> Unit {
        self.0
            .value(index)
            .map(|v| Unit::from_curie(&v))
            .unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    pub fn is_null(&self, index: usize) -> bool {
        self.0.is_null(index)
    }
}

/// A single unit that is used for all values in a column
struct UnitScalar(Unit);

impl UnitScalar {
    #[inline(always)]
    fn value(&self, _index: usize) -> Unit {
        self.0
    }
}

/// A generic strategy for mapping units across rows of another column
enum UnitCollection<'a> {
    Array(UnitArray<'a>),
    Scalar(UnitScalar),
}

impl<'a> Default for UnitCollection<'a> {
    fn default() -> Self {
        Self::unknown()
    }
}

impl<'a> UnitCollection<'a> {
    #[inline(always)]
    fn value(&self, index: usize) -> Unit {
        match self {
            UnitCollection::Array(unit_series) => unit_series.value(index),
            UnitCollection::Scalar(unit_series_singular) => unit_series_singular.value(index),
        }
    }

    fn series(unit_series: &'a ArrayRef) -> Self {
        Self::Array(UnitArray::from(unit_series))
    }

    fn singular(unit: Unit) -> Self {
        Self::Scalar(UnitScalar(unit))
    }

    fn unknown() -> Self {
        Self::Scalar(UnitScalar(Unit::Unknown))
    }
}

/// A type alias over a tuple of (primary source id, <entity>)
#[derive(Debug, Clone, Default)]
pub struct Indexed<T>(pub u64, pub T);
/// A type alias over a tuple of (primary source id, optional secondary id, <entity>)
#[derive(Debug, Clone, Default)]
pub struct DoubleIndexed<T>(pub u64, pub Option<u64>, pub T);

/// A helper trait for handling (multi-)-relationship keyed visitors over type `T`
pub trait CompoundIndexVisitor<T> {
    /// The primary source entity's id key
    fn source_index_mut(&mut self) -> &mut u64;

    /// The (potentially absent) secondary id key
    fn secondary_index_mut(&mut self) -> Option<&mut u64>;

    /// Get a mutable access to the actual thing we are visiting to build
    fn description_mut(&mut self) -> &mut T;

    /// Take the entity out of the container
    fn into_description(self) -> T;

    /// The primary source entity's id key
    fn source_index(&self) -> u64;

    /// The (potentially absent) secondary id key
    fn secondary_index(&self) -> Option<u64>;

    /// Unpack the container into a tuple of id keys and the entity description
    fn unpack(self) -> (u64, Option<u64>, T)
    where
        Self: Sized,
    {
        (
            self.source_index(),
            self.secondary_index(),
            self.into_description(),
        )
    }
}

impl<T> CompoundIndexVisitor<T> for Indexed<T> {
    fn description_mut(&mut self) -> &mut T {
        &mut self.1
    }

    fn source_index_mut(&mut self) -> &mut u64 {
        &mut self.0
    }

    fn secondary_index_mut(&mut self) -> Option<&mut u64> {
        None
    }

    fn into_description(self) -> T {
        self.1
    }

    fn source_index(&self) -> u64 {
        self.0
    }

    fn secondary_index(&self) -> Option<u64> {
        None
    }
}

impl<T> CompoundIndexVisitor<T> for DoubleIndexed<T> {
    fn description_mut(&mut self) -> &mut T {
        &mut self.2
    }

    fn source_index_mut(&mut self) -> &mut u64 {
        &mut self.0
    }

    fn secondary_index_mut(&mut self) -> Option<&mut u64> {
        self.1.as_mut()
    }

    fn into_description(self) -> T {
        self.2
    }

    fn source_index(&self) -> u64 {
        self.0
    }

    fn secondary_index(&self) -> Option<u64> {
        self.1
    }
}

impl<T: ParamDescribed> ParamDescribed for Indexed<T> {
    fn params(&self) -> &[mzdata::Param] {
        self.1.params()
    }

    fn params_mut(&mut self) -> &mut mzdata::ParamList {
        self.1.params_mut()
    }
}

impl<T: ParamDescribed> ParamDescribed for DoubleIndexed<T> {
    fn params(&self) -> &[mzdata::Param] {
        self.2.params()
    }

    fn params_mut(&mut self) -> &mut mzdata::ParamList {
        self.2.params_mut()
    }
}

/// Enclose the parallel arrays of "descriptions" and their offsets so that the borrow
/// checker knows that method calls on this instance aren't tied to the owning objects
pub struct OffsetCollection<'a, T> {
    pub(crate) descriptions: &'a mut [T],
    pub(crate) offsets: &'a [usize],
}

impl<'a, T> IntoIterator for OffsetCollection<'a, T> {
    type Item = (usize, &'a mut T);

    type IntoIter =
        std::iter::Zip<std::iter::Copied<std::slice::Iter<'a, usize>>, std::slice::IterMut<'a, T>>;

    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        self.offsets.iter().copied().zip(&mut *self.descriptions)
    }
}

impl<'a, T> OffsetCollection<'a, T> {
    fn new(descriptions: &'a mut [T], offsets: &'a [usize]) -> Self {
        Self {
            descriptions,
            offsets,
        }
    }
}

/// A measurement can have a type newer than the reader's vocabulary. Preserve its
/// accession and value even when its canonical name and unit are unavailable.
fn scalar_mobility_param(types: &AnyCURIEArray<'_>, row: usize, value: f64) -> mzdata::Param {
    let curie = types.value(row);
    let known = match curie {
        Some(curie!(MS:1002476)) => Some(("ion mobility drift time", Unit::Millisecond)),
        Some(curie!(MS:1002815)) => Some(("inverse reduced ion mobility", Unit::VoltSecondPerSquareCentimeter)),
        Some(curie!(MS:1001581)) => Some(("FAIMS compensation voltage", Unit::Volt)),
        Some(curie!(MS:1003371)) => Some(("SELEXION compensation voltage", Unit::Volt)),
        Some(curie!(MS:1003450)) => Some(("FAIMS compensation voltage ramp start", Unit::Volt)),
        Some(curie!(MS:1003451)) => Some(("FAIMS compensation voltage ramp end", Unit::Volt)),
        _ => None,
    };
    if let (Some(curie), Some((name, unit))) = (curie, known) {
        return mzdata::Param::builder().name(name).curie(curie).unit(unit).value(value).build();
    }
    let accession = match types {
        AnyCURIEArray::String(a) if !a.is_null(row) => Some(a.0.value(row).to_owned()),
        AnyCURIEArray::LargeString(a) if !a.is_null(row) => Some(a.0.value(row).to_owned()),
        _ => curie.map(|c| crate::param::curie_to_string(&c)),
    };
    if let Some(curie) = curie.filter(|c| !crate::param::is_mzp(c)) {
        return mzdata::Param::builder().name(crate::param::curie_to_string(&curie)).curie(curie).value(value).build();
    }
    let name = if let Some(accession) = accession {
        crate::param::LiteralCvParam { name: accession.clone(), accession: Some(accession), unit: None }.encode_name()
    } else {
        "ion_mobility_value".to_owned()
    };
    mzdata::Param::builder().name(name).value(value).build()
}

pub trait VisitorBuilderBase<'a, T> {
    fn iter_instances(&mut self) -> OffsetCollection<'_, T>;

    fn metadata_map(&self) -> &'a MetadataMapping;

    fn visit_scalar_mobility(&mut self, table: &StructArray, value_col: usize, type_col: usize)
    where T: ParamDescribed {
        let values = table.column(value_col);
        let as_f64 = values.as_primitive_opt::<Float64Type>();
        let as_f32 = values.as_primitive_opt::<Float32Type>();
        let types = AnyCURIEArray::try_from(table.column(type_col)).unwrap();
        for (row, target) in self.iter_instances() {
            if values.is_null(row) {
                continue;
            }
            let value = as_f64.map(|col| col.value(row)).or_else(|| as_f32.map(|col| f64::from(col.value(row))));
            if let Some(value) = value {
                let param = scalar_mobility_param(&types, row, value);
                if !target.params().contains(&param) {
                    target.add_param(param);
                }
            }
        }
    }

    fn visit_as_param(
        &mut self,
        spec_arr: &StructArray,
        index: usize,
        metacol: Option<&MetadataColumn>,
        name: Option<&str>,
    ) where
        T: ParamDescribed,
    {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }

        if let Some(group) = arr.as_struct_opt() {
            let name = spec_arr.fields()[index].name();
            self.visit_nested_params(group, self.metadata_map().member(name));
            return;
        }

        let (name, unit, accession, term_marker) = if let Some(metacol) = metacol {
            let unit = extract_unit!(metacol, spec_arr);
            let accession: Option<CURIE> = metacol.accession;
            (metacol.name.as_str(), unit, accession, metacol.term_marker)
        } else if let Some(name) = name {
            (name, Default::default(), None, false)
        } else {
            panic!("One of `metacol` or `name` must be defined")
        };

        macro_rules! convert {
            ($arr:ident) => {
                if term_marker {
                    for (i, descr) in self.iter_instances() {
                        if $arr.is_null(i) {
                            continue;
                        };
                        let mut p = mzdata::Param::builder();
                        p = p.name(&name);
                        if let Some(acc) = accession {
                            p = p.curie(acc)
                        }
                        descr.add_param(p.build());
                    }
                }
                else {
                    for (i, descr) in self.iter_instances() {
                        if $arr.is_null(i) {
                            continue;
                        };
                        let mut p = mzdata::Param::builder();
                        p = p
                            .name(&name)
                            .value($arr.value(i))
                            .unit(unit.value(i));
                        if let Some(acc) = accession {
                            p = p.curie(acc)
                        }
                        descr.add_param(p.build());
                    }
                }
            };
            ($arr:ident, $value_name:ident => $filter_exp:expr, $value_exp:expr) => {
                if term_marker {
                    for (i, descr) in self.iter_instances() {
                        if $arr.is_null(i) {
                            continue;
                        };
                        let $value_name = $arr.value(i);
                        if !$filter_exp {
                            continue
                        }
                        let mut p = mzdata::Param::builder();
                        p = p.name(&name);
                        if let Some(acc) = accession {
                            p = p.curie(acc)
                        }
                        p = $value_exp($value_name, p);

                        descr.add_param(p.build());
                    }
                }
                else {
                    for (i, descr) in self.iter_instances() {
                        if $arr.is_null(i) {
                            continue;
                        };
                        let mut p = mzdata::Param::builder();
                        p = p
                            .name(&name)
                            .value($arr.value(i))
                            .unit(unit.value(i));
                        if let Some(acc) = accession {
                            p = p.curie(acc)
                        }
                        descr.add_param(p.build());
                    }
                }
            }
        }

        match arr.data_type() {
            DataType::Int32 => {
                let arr: &Int32Array = spec_arr.column(index).as_primitive();
                convert!(arr);
            }
            DataType::Int64 => {
                let arr: &Int64Array = spec_arr.column(index).as_primitive();
                convert!(arr);
            }
            DataType::Float32 => {
                let arr: &Float32Array = spec_arr.column(index).as_primitive();
                convert!(arr);
            }
            DataType::Float64 => {
                let arr: &Float64Array = spec_arr.column(index).as_primitive();
                convert!(arr);
            }
            DataType::Boolean => {
                let arr: &BooleanArray = arr.as_boolean();
                convert!(arr, value => { value }, |value: bool, builder: MemParamBuilder| { builder.value(value) });
            }
            DataType::Utf8 | DataType::LargeUtf8 => {
                if let Some(arr) = spec_arr.column(index).as_string_opt::<i64>() {
                    convert!(arr, value => { true }, string_to_curie_or_value);
                } else if let Some(arr) = spec_arr.column(index).as_string_opt::<i32>() {
                    convert!(arr, value => { true }, string_to_curie_or_value);
                } else {
                    panic!(
                        "Unsupported data type: {:?} for {metacol:?}",
                        spec_arr.column(index).data_type()
                    );
                }
            }
            DataType::UInt32 => {
                let arr: &UInt32Array = spec_arr.column(index).as_primitive();
                convert!(arr);
            }
            DataType::UInt64 => {
                // mzdata's integral parameter is signed. Keep out-of-range counts
                // in decimal form instead of overflowing into a negative value.
                let values = arr.as_primitive::<UInt64Type>();
                for (row, target) in self.iter_instances() {
                    if values.is_null(row) { continue; }
                    let v = values.value(row);
                    let mut p = mzdata::Param::builder().name(name).unit(unit.value(row));
                    if let Some(c) = accession { p = p.curie(c); }
                    if !term_marker {
                        p = match i64::try_from(v) {
                            Ok(n) => p.value(n),
                            Err(_) => p.value(mzdata::params::Value::String(v.to_string())),
                        };
                    }
                    target.add_param(p.build());
                }
            }
            _ => {
                // Promoted metadata may use any Parquet type. Preserve small
                // integers as numbers and nested lists as Draft 6 JSON text.
                use arrow::json::writer::{make_encoder, EncoderOptions};
                let options = EncoderOptions::default().with_explicit_nulls(true);
                let fields = spec_arr.fields();
                let mut encoder = make_encoder(&fields[index], arr.as_ref(), &options).ok();
                let mut buffer = Vec::new();
                for (row, target) in self.iter_instances() {
                    if arr.is_null(row) { continue; }
                    let mut p = mzdata::Param::builder().name(name).unit(unit.value(row));
                    if let Some(c) = accession { p = p.curie(c); }
                    if !term_marker {
                        let value = if let Some(encoder) = encoder.as_mut() {
                            buffer.clear();
                            encoder.encode(row, &mut buffer);
                            let encoded = std::str::from_utf8(&buffer).expect("Arrow JSON is UTF-8");
                            match serde_json::from_str::<serde_json::Value>(encoded) {
                                Ok(serde_json::Value::Number(n)) if n.is_i64() => mzdata::params::Value::Int(n.as_i64().unwrap()),
                                Ok(serde_json::Value::Number(n)) if n.is_f64() => mzdata::params::Value::Float(n.as_f64().unwrap()),
                                Ok(serde_json::Value::String(v)) => mzdata::params::Value::String(v),
                                _ => mzdata::params::Value::String(encoded.to_owned()),
                            }
                        } else if let Ok(text) = arrow::util::display::array_value_to_string(arr, row) {
                            mzdata::params::Value::String(text)
                        } else {
                            log::warn!("Unable to render promoted parameter {name} of Arrow type {}", arr.data_type());
                            continue;
                        };
                        p = p.value(value);
                    }
                    target.add_param(p.build());
                }
            }
        }
    }

    fn visit_nested_params(&mut self, group: &StructArray, mapping: Option<&MetadataMapping>)
    where
        T: ParamDescribed,
    {
        let (fields, arrays) = group.flatten();
        let group = StructArray::new(fields, arrays, None);
        for (index, name) in group.column_names().into_iter().enumerate() {
            if name == "parameters" {
                self.visit_parameters(&group, &[]);
            } else if let Some(spec) = mapping.and_then(|m| m.traverse::<&str>(&[], name)) {
                self.visit_as_param(&group, index, Some(spec), None);
            } else if let Some(child) = group.column(index).as_struct_opt() {
                self.visit_nested_params(child, mapping.and_then(|m| m.member(name)));
            }
        }
    }

    fn visit_processing_id(&mut self, entries: &StructArray, index: usize) where T: ParamDescribed {
        let Ok(Some(column)) = crate::param::processing_id_strings(entries.column(index)) else { return };
        let ids = column.as_string::<i64>();
        for (row, description) in self.iter_instances() {
            if ids.is_valid(row) {
                let id = ids.value(row);
                description.add_param(mzdata::Param::new_key_value(
                    crate::param::ENTITY_PROCESSING_PARAM,
                    mzdata::params::Value::String(id.into()),
                ));
            }
        }
    }

    fn visit_parameters(&mut self, struct_arr: &StructArray, skip_params: &[CURIE]) where T: ParamDescribed {
        let params_array = struct_arr.column_by_name("parameters").unwrap();
        macro_rules! process {
            ($params_array:expr) => {
                for (i, descr) in self.iter_instances() {
                    if $params_array.is_null(i) {
                        continue;
                    }
                    let params = $params_array.value(i);
                    let params = ParameterVisitor::new(params.as_struct()).build();

                    for p in params {
                        if let Some(acc) = p.curie() {
                            if !skip_params.contains(&acc) {
                                descr.add_param(p);
                            }
                        } else {
                            descr.add_param(p);
                        }
                    }
                }
            };
        }
        if let Some(params_array) = params_array.as_list_opt::<i64>() {
            process!(params_array);
        } else if let Some(params_array) = params_array.as_list_opt::<i32>() {
            process!(params_array);
        } else {
            panic!("{:?} not supported", params_array.data_type());
        }
    }
}

// TODO: Use the parsed CURIE to also get the correct term name.
// Figure out how to do proper context piping to let this use a
// faster local cache.
#[inline(always)]
fn string_to_curie_or_value(value: &str, builder: MemParamBuilder) -> MemParamBuilder {
    if let Ok(acc) = crate::param::parse_curie(value) {
        builder.curie(acc)
    } else {
        builder.value(value)
    }
}


pub trait VisitorBuilder3<'a, T>: VisitorBuilderBase<'a, DoubleIndexed<T>>
where
    DoubleIndexed<T>: CompoundIndexVisitor<T>,
{

    fn visit_precursor_index(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index).as_primitive::<UInt64Type>();
        for (i, descr) in self.iter_instances() {
            if arr.is_null(i) {
                continue;
            };
            descr.1 = Some(arr.value(i));
        }
    }
}

pub struct MzScanVisitor<'a> {
    pub(crate) descriptions: &'a mut [Indexed<ScanEvent>],
    pub(crate) metadata_map: &'a MetadataMapping,
    pub(crate) base_offset: usize,
    pub(crate) offsets: Vec<usize>,
}

impl<'a> VisitorBuilderBase<'a, Indexed<ScanEvent>> for MzScanVisitor<'a> {
    fn iter_instances(&mut self) -> OffsetCollection<'_, Indexed<ScanEvent>> {
        OffsetCollection::new(self.descriptions, &self.offsets)
    }

    fn metadata_map(&self) -> &'a MetadataMapping {
        self.metadata_map
    }
}

// TODO: add IM ramp splitting
#[derive(Debug, Clone, Copy, Default)]
struct ScanWindowSchema {
    lower_limit: Option<usize>,
    upper_limit: Option<usize>,
    #[allow(unused)]
    unit: Option<CURIE>,
    parameters: Option<usize>,
}

impl ScanWindowSchema {
    fn has_window(&self) -> bool {
        self.lower_limit.is_some() && self.upper_limit.is_some()
    }

    fn limit_arrays<'a>(
        &self,
        scan_window_array: &'a StructArray,
    ) -> Option<(&'a std::sync::Arc<dyn Array>, &'a std::sync::Arc<dyn Array>)> {
        self.has_window().then(|| {
            let lower_limit_arr = scan_window_array.column(self.lower_limit.unwrap());
            let upper_limit_arr = scan_window_array.column(self.upper_limit.unwrap());
            (lower_limit_arr, upper_limit_arr)
        })
    }
}

impl<'a> MzScanVisitor<'a> {
    pub fn new(
        descriptions: &'a mut [Indexed<ScanEvent>],
        metadata_map: &'a MetadataMapping,
        base_offset: usize,
        offsets: Vec<usize>,
    ) -> Self {
        Self {
            descriptions,
            metadata_map,
            base_offset,
            offsets,
        }
    }

    fn visit_index(&mut self, spec_arr: &StructArray, index: usize) {
        visit_source_index!(self, spec_arr, index);
    }

    fn visit_instrument_configuration_ref(&mut self, spec_arr: &StructArray, index: usize) {
        macro_rules! pack {
            ($arr:ident) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    descr.instrument_configuration_id = $arr.value(i) as u32;
                }
            };
        }

        let arr = spec_arr.column(index);

        if let Some(arr) = arr.as_primitive_opt::<UInt32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int64Type>() {
            pack!(arr);
        } else {
            unimplemented!("{:?}", arr.data_type());
        }
    }

    fn visit_preset_scan_configuration(&mut self, spec_arr: &StructArray, index: usize) {
        macro_rules! pack {
            ($arr:ident) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let p = mzdata::Param::builder()
                        .name("preset scan configuration")
                        .curie(mzdata::curie!(MS:1000616))
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        if let Some(arr) = arr.as_primitive_opt::<UInt32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int64Type>() {
            pack!(arr);
        } else {
            unimplemented!("{:?}", arr.data_type());
        }
    }

    fn visit_filter_string(&mut self, spec_arr: &StructArray, index: usize) {
        macro_rules! pack {
            ($arr:ident) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let p = mzdata::Param::builder()
                        .name("filter string")
                        .curie(mzdata::curie!(MS:1000512))
                        .value($arr.value(i))
                        .build();
                    descr.add_param(p);
                }
            };
        }

        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        if let Some(arr) = arr.as_string_opt::<i32>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_string_opt::<i64>() {
            pack!(arr);
        } else {
            unimplemented!("{:?}", arr.data_type());
        }
    }

    fn visit_scan_start_time(&mut self, spec_arr: &StructArray, index: usize, units: UnitCollection<'_>) {
        let arr = spec_arr.column(index);
        // A null start time is one the scan does not state: NaN, where mzdata's model would hold its
        // default 0, a time of its own. Archives written before 0.20 store a 0 there instead, which
        // reads as before.
        if arr.null_count() == arr.len() {
            for (_, Indexed(_, descr)) in self.offsets.iter().zip(self.descriptions.iter_mut()) {
                descr.start_time = f64::NAN;
            }
            return;
        }
        let mut warned = false;
        let mut scalar = |unit: Unit| match unit {
            // A column or row without a unit keeps the minute default.
            Unit::Minute | Unit::Unknown => 1.0,
            Unit::Second => 1.0 / 60.0,
            Unit::Millisecond => 1.0 / (60.0 * 1000.0),
            _ => {
                if !std::mem::replace(&mut warned, true) {
                    log::error!("A unit {unit} other than a time unit provided, defaulting to minutes");
                }
                1.0
            }
        };
        macro_rules! pack {
            ($arr:ident) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        descr.start_time = f64::NAN;
                        continue;
                    };
                    descr.start_time = $arr.value(i) as f64 * scalar(units.value(i));
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else {
            todo!(
                "{:?} for {index} in {:?}",
                arr.data_type(),
                spec_arr.fields()
            );
        }
    }

    fn visit_injection_time(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        macro_rules! pack {
            ($arr:ident) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    descr.injection_time = $arr.value(i) as f32;
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else {
            todo!("{:?}", arr.data_type());
        }
    }

    fn visit_scan_windows_inner(
        scan_window_array: &StructArray,
        spec: Option<&ScanWindowSchema>,
    ) -> Vec<ScanWindow> {
        let (lower_limit_arr, upper_limit_arr) = if let Some(spec) = spec {
            if let Some((lower_limit_arr, upper_limit_arr)) = spec.limit_arrays(scan_window_array) {
                (lower_limit_arr, upper_limit_arr)
            } else {
                let lower_limit_arr = scan_window_array.column(0);
                let upper_limit_arr = scan_window_array.column(1);
                (lower_limit_arr, upper_limit_arr)
            }
        } else {
            let lower_limit_arr = scan_window_array.column(0);
            let upper_limit_arr = scan_window_array.column(1);
            (lower_limit_arr, upper_limit_arr)
        };
        let n = lower_limit_arr.len();
        let mut windows: Vec<ScanWindow> = Vec::with_capacity(n);
        windows.resize(n, Default::default());

        macro_rules! pack {
            ($dtype:ty) => {
                let lower_limit_arr = lower_limit_arr.as_primitive::<$dtype>();
                let upper_limit_arr = upper_limit_arr.as_primitive::<$dtype>();
                for (i, window) in windows.iter_mut().enumerate() {
                    window.lower_bound = lower_limit_arr.value(i) as f32;
                    window.upper_bound = upper_limit_arr.value(i) as f32;
                }
            };
        }

        if matches!(lower_limit_arr.data_type(), DataType::Float32) {
            pack!(Float32Type);
        } else if matches!(lower_limit_arr.data_type(), DataType::Float64) {
            pack!(Float64Type);
        } else {
            todo!("{:?} is not implemented", lower_limit_arr.data_type());
        }
        windows
    }

    fn visit_scan_windows(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        macro_rules! pack {
            ($arr:ident, $spec:expr) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    let windows = $arr.value(i);
                    let windows = windows.as_struct();
                    descr.scan_windows = Self::visit_scan_windows_inner(windows, $spec);
                }
            };
        }

        let mut schema = ScanWindowSchema::default();
        macro_rules! window_schema_from {
            ($fields:expr, $node:expr) => {
                for (i, f) in $fields.iter().enumerate() {
                    if let Some(col) = $node.traverse::<&str>(&[], f.name()) {
                        match col.accession {
                            Some(curie!(MS:1000501)) => {
                                schema.lower_limit = Some(i);
                            }
                            Some(curie!(MS:1000500)) => {
                                schema.upper_limit = Some(i);
                            }
                            _ => {}
                        }
                    } else {
                        match f.name().as_str() {
                            "parameters" => {
                                schema.parameters = Some(i);
                            }
                            _ => {}
                        }
                    }
                }
            };
        }

        if let Some(node) = self.metadata_map.member("scan_windows") {
            if let Some(arr) = arr.as_list_opt::<i64>() {
                if let DataType::Struct(fields) = arr.value_type() {
                    window_schema_from!(fields, node);
                }
                pack!(arr, Some(&schema));
            } else if let Some(arr) = arr.as_list_opt::<i32>() {
                if let DataType::Struct(fields) = arr.value_type() {
                    window_schema_from!(fields, node);
                }
                pack!(arr, Some(&schema));
            } else {
                unimplemented!("{:?}", arr.data_type())
            }
        }
    }



    fn visit_spectrum_reference(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        macro_rules! pack {
            ($arr:ident) => {
                for (i, Indexed(_, descr)) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    descr.spectrum_reference = Some($arr.value(i).into());
                }
            };
        }
        if let Some(arr) = arr.as_string_opt::<i32>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_string_opt::<i64>() {
            pack!(arr);
        } else {
            todo!("{:?}", arr.data_type());
        }
    }

    pub fn visit(&mut self, spec_arr: &StructArray) {
        let names = spec_arr.column_names();
        let mut visited = vec![false; spec_arr.num_columns()];
        // Must visit the index first, to infer null spacing
        if let Some(i) = names.iter().position(|v| *v == "source_index") {
            self.visit_index(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Scan arrays did not contain \"source_index\" column");
            panic!("Scan arrays did not contain \"source_index\" column: {names:?}");
        }

        let mut ion_mobility_value_index = None;
        let mut ion_mobility_type_index = None;

        for (_, (index, colname)) in visited
            .iter()
            .zip(names.into_iter().enumerate())
            .filter(|(seen, _)| !**seen)
        {
            if let Some(colspec) = self.metadata_map().traverse::<&str>(&[], colname) {
                if let Some(accession) = colspec.accession {
                    match accession {
                        curie!(MS:1000512) => self.visit_filter_string(spec_arr, index),
                        curie!(MS:1000616) => self.visit_preset_scan_configuration(spec_arr, index),
                        curie!(MS:1000016) => {
                            let units = extract_unit!(colspec, spec_arr);
                            self.visit_scan_start_time(spec_arr, index, units);
                        }
                        curie!(MS:1000927) => self.visit_injection_time(spec_arr, index),
                        _ => self.visit_as_param(spec_arr, index, Some(colspec), None),
                    }
                } else {
                    self.visit_as_param(spec_arr, index, Some(colspec), None);
                }
            } else {
                log::trace!("Visiting scan {colname} ({index})");
                match colname {
                    "parameters" => self.visit_parameters(spec_arr, &[]),
                    "scan_index" => {}
                    "spectrum_reference" => self.visit_spectrum_reference(spec_arr, index),
                    "instrument_configuration_ref" | "instrument_configuration_id" => {
                        self.visit_instrument_configuration_ref(spec_arr, index)
                    }
                    "scan_windows" => self.visit_scan_windows(spec_arr, index),
                    "ion_mobility_value" => ion_mobility_value_index = Some(index),
                    "ion_mobility_type" => ion_mobility_type_index = Some(index),
                    "scan_start_time" => {
                        self.visit_scan_start_time(spec_arr, index, UnitCollection::unknown())
                    }
                    "injection_time" | "ion_injection_time" => self.visit_injection_time(spec_arr, index),
                    "filter_string" => self.visit_filter_string(spec_arr, index),
                    "preset_scan_configuration" => {
                        self.visit_preset_scan_configuration(spec_arr, index)
                    }
                    _ => {
                        log::trace!("Visited unspecified column {colname}");
                        let metacol = MetadataColumn::new(
                            colname.to_string(),
                            vec![colname.to_string()],
                            None,
                        );
                        self.visit_as_param(spec_arr, index, Some(&metacol), Some(colname));
                    }
                }
            }
        }

        if let (Some(ion_mobility_value_index), Some(ion_mobility_type_index)) =
            (ion_mobility_value_index, ion_mobility_type_index)
        {
            self.visit_scalar_mobility(spec_arr, ion_mobility_value_index, ion_mobility_type_index);
        }
    }
}

pub struct MzPrecursorVisitor<'a> {
    pub(crate) descriptions: &'a mut [DoubleIndexed<Precursor>],
    pub(crate) metadata_map: &'a MetadataMapping,
    pub(crate) base_offset: usize,
    pub(crate) offsets: Vec<usize>,
}

impl<'a> VisitorBuilderBase<'a, DoubleIndexed<Precursor>> for MzPrecursorVisitor<'a> {
    fn iter_instances(&mut self) -> OffsetCollection<'_, DoubleIndexed<Precursor>> {
        OffsetCollection::new(self.descriptions, &self.offsets)
    }

    fn metadata_map(&self) -> &'a MetadataMapping {
        self.metadata_map
    }
}

impl<'a> VisitorBuilder3<'a, Precursor> for MzPrecursorVisitor<'a> {}

impl<'a> MzPrecursorVisitor<'a> {
    pub fn new(
        descriptions: &'a mut [DoubleIndexed<Precursor>],
        metadata_map: &'a MetadataMapping,
        base_offset: usize,
        offsets: Vec<usize>,
    ) -> Self {
        Self {
            descriptions,
            metadata_map,
            base_offset,
            offsets,
        }
    }

    fn visit_source_index(&mut self, spec_arr: &StructArray, index: usize) {
        visit_source_index!(self, spec_arr, index);
    }

    fn visit_precursor_ms_level(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        let Ok(arr) = arrow::compute::cast(arr, &DataType::Int64) else { return };
        let arr = arr.as_primitive::<arrow::datatypes::Int64Type>();
        for (index, descr) in self.iter_instances() {
            if arr.is_null(index) {
                continue;
            }
            let window = &mut descr.description_mut().isolation_window;
            if crate::param::stated_precursor_ms_level(window).is_none() {
                window.add_param(mzdata::Param::builder().name(crate::param::PRECURSOR_MS_LEVEL).value(arr.value(index)).build());
            }
        }
    }

    fn visit_precursor_id(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        macro_rules! process {
            ($arr:expr) => {
                for (index, descr) in self.iter_instances() {
                    if $arr.is_null(index) {
                        continue;
                    }
                    descr.description_mut().precursor_id = Some($arr.value(index).to_string());
                }
            };
        }
        if let Some(arr) = arr.as_string_opt::<i64>() {
            process!(arr);
        } else if let Some(arr) = arr.as_string_opt::<i32>() {
            process!(arr);
        } else {
            panic!("Unsupported data type: {:?}", arr.data_type());
        }
    }

    // Isolation window columns

    fn visit_isolation_window_target(&mut self, arr: &ArrayRef, _col: &MetadataColumn) {
        macro_rules! process {
            ($arr:expr) => {
                for (offset, descr) in self.iter_instances() {
                    if $arr.is_null(offset) {
                        continue;
                    }
                    let descr = descr.description_mut();
                    descr.isolation_window.target = $arr.value(offset) as f32;
                    descr.isolation_window.flags = mzdata::spectrum::IsolationWindowState::Explicit;
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            process!(arr);
        } else {
            panic!("Unsupported data type: {:?}", arr.data_type());
        }
    }

    fn visit_isolation_window_lower_offset(&mut self, arr: &ArrayRef, _col: &MetadataColumn) {
        macro_rules! process {
            ($arr:expr) => {
                for (offset, descr) in self.iter_instances() {
                    if $arr.is_null(offset) {
                        continue;
                    }
                    let descr = descr.description_mut();
                    descr.isolation_window.lower_bound =
                        descr.isolation_window.target - $arr.value(offset) as f32;
                    descr.isolation_window.flags = mzdata::spectrum::IsolationWindowState::Explicit;
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            process!(arr);
        } else {
            panic!("Unsupported data type: {:?}", arr.data_type());
        }
    }

    fn visit_isolation_window_upper_offset(&mut self, arr: &ArrayRef, _col: &MetadataColumn) {
        macro_rules! process {
            ($arr:expr) => {
                for (offset, descr) in self.iter_instances() {
                    if $arr.is_null(offset) {
                        continue;
                    }
                    let descr = descr.description_mut();
                    descr.isolation_window.upper_bound =
                        descr.isolation_window.target + $arr.value(offset) as f32;
                    descr.isolation_window.flags = mzdata::spectrum::IsolationWindowState::Explicit;
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            process!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            process!(arr);
        } else {
            panic!("Unsupported data type: {:?}", arr.data_type());
        }
    }

    fn visit_isolation_window(&mut self, spec_arr: &StructArray, index: usize) {
        let root = spec_arr.column(index).as_struct();
        if let Some(parameters) = root.column_by_name("parameters") {
            use crate::param::{
                LiteralCvParam, MOBILITY_WINDOW_DERIVATION, carry_precursor_window_param, curie_to_string,
                precursor_mobility_accession,
            };
            macro_rules! visit_parameters {
                ($list:expr) => {
                    for (i, descr) in self.iter_instances() {
                        if root.is_null(i) || $list.is_null(i) {
                            continue;
                        }
                        let row = $list.value(i);
                        let Some(row) = row.as_struct_opt() else { continue };
                        for param in ParameterVisitor::new(row).build() {
                            let literal = LiteralCvParam::decode_name(&param.name).unwrap_or_else(|| {
                                LiteralCvParam {
                                    name: param.name.clone(),
                                    accession: param.curie().map(|c| curie_to_string(&c)),
                                    unit: param.unit.to_curie().map(|c| curie_to_string(&c)),
                                }
                            });
                            if literal.accession.as_deref().is_some_and(precursor_mobility_accession)
                                || (literal.accession.is_none() && literal.name == MOBILITY_WINDOW_DERIVATION)
                            {
                                descr.description_mut().activation.add_param(
                                    carry_precursor_window_param(literal, param.value),
                                );
                            }
                        }
                    }
                };
            }
            if let Some(list) = parameters.as_list_opt::<i64>() {
                visit_parameters!(list);
            } else if let Some(list) = parameters.as_list_opt::<i32>() {
                visit_parameters!(list);
            }
        }

        if let Some(isolation_window_map) = self.metadata_map().member("isolation_window") {
            for (field, arr) in root.fields().iter().zip(root.columns()) {
                if let Some(col) = isolation_window_map.traverse::<&str>(&[], field.name().as_str())
                {
                    if let Some(accession) = col.accession {
                        match accession {
                            curie!(MS:1000827) => self.visit_isolation_window_target(arr, col),
                            _ => {}
                        }
                    }
                }
            }
            for (field, arr) in root.fields().iter().zip(root.columns()) {
                if let Some(col) = isolation_window_map.traverse::<&str>(&[], field.name().as_str())
                {
                    if let Some(accession) = col.accession {
                        match accession {
                            curie!(MS:1000828) => {
                                self.visit_isolation_window_lower_offset(arr, col)
                            }
                            curie!(MS:1000829) => {
                                self.visit_isolation_window_upper_offset(arr, col)
                            }
                            curie!(MS:1000827) => {}
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // Activation columns

    fn visit_activation(&mut self, spec_arr: &StructArray, index: usize) {
        let spec_arr = spec_arr.column(index).as_struct();
        let Some(params_array) = spec_arr.column_by_name("parameters") else {
            self.visit_activation_columns(spec_arr);
            return;
        };

        macro_rules! process {
            ($params_array:expr) => {
                for (i, descr) in self.iter_instances() {
                    if $params_array.is_null(i) {
                        continue;
                    }
                    let params = $params_array.value(i);
                    let params = params.as_struct();

                    let params = ParameterVisitor::new(params).build();
                    let descr = descr.description_mut();
                    for p in params {
                        if let Some(acc) = p.curie() {
                            match acc {
                                curie!(MS:1000045) => {
                                    let val: mzdata::params::Value = p.value;
                                    descr.activation.energy = val.to_f32().unwrap();
                                }
                                _ => {
                                    if mzdata::spectrum::Activation::is_param_activation(&p) {
                                        descr.activation.methods_mut().push(p.into());
                                    } else {
                                        descr.activation.add_param(p);
                                    }
                                }
                            }
                        } else {
                            descr.activation.add_param(p);
                        }
                    }
                }
            };
        }

        if let Some(params_array) = params_array.as_list_opt::<i64>() {
            process!(params_array);
        } else if let Some(params_array) = params_array.as_list_opt::<i32>() {
            process!(params_array);
        } else {
            panic!("Unsupported data type: {:?}", params_array.data_type());
        }
        self.visit_activation_columns(spec_arr);
    }

    /// The activation group's promoted columns. DELIBERATE DEVIATION (not upstream, which reads the
    /// `parameters` list alone, as of `93c1982`): the writer ([`crate::writer::visitor`]'s
    /// `ActivationBuilder`) moves the dissociation method (MS:1000044, a child term) to
    /// `dissociation_method` and the collision energy (MS:1000045) to `collision_energy`, and masks
    /// both out of `parameters`. Read `parameters` alone, every precursor of every archive came back
    /// with no dissociation method and an energy of 0 (a dia-PASEF MS2 frame's `CID, 48.46 eV`
    /// became `collision energy 0` in the mzML export). A column is found by its accession in the
    /// facet's column mapping, else by the writer's name for it. The column's method goes first, as
    /// the writer ranks it: the list's are the supplemental ones. To be proposed upstream.
    fn visit_activation_columns(&mut self, activation: &StructArray) {
        let mapping = self.metadata_map().member("activation");
        for (field, arr) in activation.fields().iter().zip(activation.columns()) {
            let name = field.name().as_str();
            let accession = mapping
                .and_then(|m| m.traverse::<&str>(&[], name))
                .and_then(|col| col.accession)
                .or(match name {
                    "dissociation_method" => Some(curie!(MS:1000044)),
                    "collision_energy" => Some(curie!(MS:1000045)),
                    _ => None,
                });
            match accession {
                Some(curie!(MS:1000044)) => {
                    if arr.as_string_opt::<i32>().is_none()
                        && arr.as_string_opt::<i64>().is_none()
                        && arr.as_struct_opt().is_none()
                    {
                        continue;
                    }
                    let methods = AnyCURIEArray::try_from(arr).unwrap();
                    for (i, descr) in self.iter_instances() {
                        let Some(method) = methods
                            .value(i)
                            .and_then(|c| mzdata::meta::DissociationMethodTerm::from_curie(&c))
                        else {
                            continue;
                        };
                        let activation = &mut descr.description_mut().activation;
                        if !activation.methods().contains(&method) {
                            activation.methods_mut().insert(0, method);
                        }
                    }
                }
                Some(curie!(MS:1000045)) => {
                    macro_rules! energy {
                        ($arr:expr) => {
                            for (i, descr) in self.iter_instances() {
                                if !$arr.is_null(i) {
                                    descr.description_mut().activation.energy = $arr.value(i) as f32;
                                }
                            }
                        };
                    }
                    if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
                        energy!(arr);
                    } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
                        energy!(arr);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn visit(&mut self, spec_arr: &StructArray) {
        let names = spec_arr.column_names();
        let mut visited = vec![false; spec_arr.num_columns()];

        // Must visit the index first, to infer null spacing
        if let Some(i) = names.iter().position(|v| *v == "source_index") {
            self.visit_source_index(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Precursor arrays did not contain \"source_index\" column");
            panic!("Precursor arrays missing \"source_index\" column: {names:?}");
        }

        if let Some(i) = names.iter().position(|v| *v == "precursor_index") {
            self.visit_precursor_index(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Precursor arrays did not contain \"precursor_index\" column");
        }

        for (_, (index, colname)) in visited
            .into_iter()
            .zip(names.into_iter().enumerate())
            .filter(|(seen, _)| !seen)
        {
            log::trace!("Visiting precursor {colname} ({index})");
            match colname {
                "activation" => self.visit_activation(spec_arr, index),
                "isolation_window" => self.visit_isolation_window(spec_arr, index),
                "precursor_id" => self.visit_precursor_id(spec_arr, index),
                // VENDORED PATCH (census 2026-12-03): the precursor spectrum's MS level, back where
                // an mzML states it (`crate::param::stated_precursor_ms_level`).
                "ms_level" => self.visit_precursor_ms_level(spec_arr, index),
                _ => {
                    // self.visit_as_param(spec_arr, index, None, Some(colname));
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SelectedIonMetadata {
    pub(crate) ion: SelectedIon,
    pub(crate) owner: Option<u32>,
}

impl From<SelectedIon> for SelectedIonMetadata {
    fn from(ion: SelectedIon) -> Self {
        Self { ion, owner: None }
    }
}

impl From<SelectedIonMetadata> for SelectedIon {
    fn from(value: SelectedIonMetadata) -> Self {
        value.ion
    }
}

impl std::ops::Deref for SelectedIonMetadata {
    type Target = SelectedIon;

    fn deref(&self) -> &Self::Target {
        &self.ion
    }
}

impl std::ops::DerefMut for SelectedIonMetadata {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ion
    }
}

impl ParamDescribed for SelectedIonMetadata {
    fn params(&self) -> &[mzdata::Param] {
        self.ion.params()
    }

    fn params_mut(&mut self) -> &mut Vec<mzdata::Param> {
        self.ion.params_mut()
    }
}

pub struct MzSelectedIonVisitor<'a> {
    pub(crate) descriptions: &'a mut [DoubleIndexed<SelectedIonMetadata>],
    pub(crate) metadata_map: &'a MetadataMapping,
    pub(crate) base_offset: usize,
    pub(crate) offsets: Vec<usize>,
}

impl<'a> VisitorBuilderBase<'a, DoubleIndexed<SelectedIonMetadata>> for MzSelectedIonVisitor<'a> {
    fn iter_instances(&mut self) -> OffsetCollection<'_, DoubleIndexed<SelectedIonMetadata>> {
        OffsetCollection::new(self.descriptions, &self.offsets)
    }

    fn metadata_map(&self) -> &'a MetadataMapping {
        self.metadata_map
    }
}

impl<'a> VisitorBuilder3<'a, SelectedIonMetadata> for MzSelectedIonVisitor<'a> {}

impl<'a> MzSelectedIonVisitor<'a> {
    pub fn new(
        descriptions: &'a mut [DoubleIndexed<SelectedIonMetadata>],
        metadata_map: &'a MetadataMapping,
        base_offset: usize,
        offsets: Vec<usize>,
    ) -> Self {
        Self {
            descriptions,
            metadata_map,
            base_offset,
            offsets,
        }
    }

    fn visit_source_index(&mut self, spec_arr: &StructArray, index: usize) {
        visit_source_index!(self, spec_arr, index);
    }

    fn visit_selected_ion_mz(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        macro_rules! pack {
            ($arr:ident) => {
                for (i, descr) in self.iter_instances() {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let descr = descr.description_mut();
                    descr.mz = $arr.value(i) as f64;
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else {
            todo!("{:?}", arr.data_type());
        }
    }

    fn visit_peak_intensity(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        macro_rules! pack {
            ($arr:ident) => {
                for (i, descr) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    if $arr.is_null(i) {
                        continue;
                    };
                    let descr = descr.description_mut();
                    let intensity = $arr.value(i) as f32;
                    // Preserve explicit zero through mzdata's scalar projection.
                    descr.intensity = if intensity == 0.0 { -0.0 } else { intensity };
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else {
            todo!("{:?}", arr.data_type());
        }
    }

    fn visit_charge(&mut self, spec_arr: &StructArray, index: usize) {
        let arr = spec_arr.column(index);
        if arr.null_count() == arr.len() {
            return;
        }
        macro_rules! pack {
            ($arr:ident) => {
                for (i, descr) in self
                    .offsets
                    .iter()
                    .copied()
                    .zip(self.descriptions.iter_mut())
                {
                    let descr = descr.description_mut();
                    if $arr.is_null(i) {
                        descr.charge = None;
                    } else {
                        descr.charge = Some($arr.value(i) as i32);
                    }
                }
            };
        }
        if let Some(arr) = arr.as_primitive_opt::<Float32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Float64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int64Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<Int32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt32Type>() {
            pack!(arr);
        } else if let Some(arr) = arr.as_primitive_opt::<UInt64Type>() {
            pack!(arr);
        } else {
            todo!("{:?}", arr.data_type());
        }
    }



    pub fn visit(&mut self, spec_arr: &StructArray) {
        let names = spec_arr.column_names();
        let mut visited = vec![false; spec_arr.num_columns()];

        // Must visit the index first, to infer null spacing
        if let Some(i) = names.iter().position(|v| *v == "source_index") {
            self.visit_source_index(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Precursor arrays did not contain \"source_index\" column");
            panic!("Precursor arrays did not contain \"source_index\" column: {names:?}");
        }

        if let Some(i) = names.iter().position(|v| *v == "precursor_index") {
            self.visit_precursor_index(spec_arr, i);
            visited[i] = true;
        } else {
            log::error!("Precursor arrays did not contain \"precursor_index\" column");
        }

        let mut ion_mobility_value_index = None;
        let mut ion_mobility_type_index = None;

        for (_, (index, colname)) in visited
            .into_iter()
            .zip(names.into_iter().enumerate())
            .filter(|(seen, _)| !seen)
        {
            if colname == "selected_ion_index" {
                // A row identifier, never an ownership FK or a scientific parameter.
                continue;
            }
            let mapping = self.metadata_map().traverse::<&str>(&[], colname);
            if mapping.is_some_and(crate::param::is_precursor_ordinal_mapping)
                && let Some(values) = spec_arr.column(index).as_primitive_opt::<UInt32Type>()
            {
                for (i, descr) in self.iter_instances() {
                    descr.2.owner = (!values.is_null(i)).then(|| values.value(i));
                }
            } else if let Some(col) = mapping {
                if let Some(accession) = col.accession {
                    match accession {
                        curie!(MS:1000744) => self.visit_selected_ion_mz(spec_arr, index),
                        curie!(MS:1000041) => self.visit_charge(spec_arr, index),
                        curie!(MS:1000042) => self.visit_peak_intensity(spec_arr, index),
                        _ => self.visit_as_param(spec_arr, index, Some(col), None),
                    }
                } else {
                    self.visit_as_param(spec_arr, index, Some(col), None);
                }
            } else {
                log::trace!("Visiting selected ion {colname} ({index})");
                match colname {
                    "parameters" => self.visit_parameters(spec_arr, &[]),
                    "ion_mobility_value" => ion_mobility_value_index = Some(index),
                    "ion_mobility_type" => ion_mobility_type_index = Some(index),
                    "selected_ion_mz" => self.visit_selected_ion_mz(spec_arr, index),
                    "charge_state" => self.visit_charge(spec_arr, index),
                    "intensity" | "peak_intensity" => self.visit_peak_intensity(spec_arr, index),
                    _ => {
                        log::trace!("Visited unspecified column {colname}");
                        self.visit_as_param(spec_arr, index, None, Some(colname));
                    }
                }
            }
        }

        if let (Some(ion_mobility_value_index), Some(ion_mobility_type_index)) =
            (ion_mobility_value_index, ion_mobility_type_index)
        {
            self.visit_scalar_mobility(spec_arr, ion_mobility_value_index, ion_mobility_type_index);
        }
    }
}

pub struct MzChromatogramBuilder<'a> {
    pub(crate) descriptions: &'a mut [ChromatogramDescription],
    pub(crate) metadata_map: &'a MetadataMapping,
    pub(crate) base_offset: usize,
    pub(crate) offsets: Vec<usize>,
}

impl<'a> VisitorBuilderBase<'a, ChromatogramDescription> for MzChromatogramBuilder<'a> {
    fn iter_instances(&mut self) -> OffsetCollection<'_, ChromatogramDescription> {
        OffsetCollection::new(self.descriptions, &self.offsets)
    }

    fn metadata_map(&self) -> &'a MetadataMapping {
        self.metadata_map
    }
}

impl<'a> MzChromatogramBuilder<'a> {
    pub fn new(
        descriptions: &'a mut [ChromatogramDescription],
        metadata_map: &'a MetadataMapping,
        base_offset: usize,
    ) -> Self {
        Self {
            descriptions,
            metadata_map,
            base_offset,
            offsets: Vec::new(),
        }
    }

    fn visit_index(&mut self, chrom_arr: &StructArray, index: usize) {
        let arr = chrom_arr.column(index).as_primitive::<UInt64Type>();
        let mut offsets = Vec::with_capacity(self.descriptions.len());
        let mut j = 0;
        for (i, descr) in self.descriptions.iter_mut().enumerate() {
            while arr.is_null(self.base_offset + i + j) {
                j += 1;
            }
            let val = arr.value(self.base_offset + i + j);
            offsets.push(self.base_offset + i + j);
            descr.index = val as usize;
        }
        self.offsets = offsets
    }

    fn visit_id(&mut self, chrom_arr: &StructArray, index: usize) {
        macro_rules! process {
            ($idx_type:ty) => {
                if let Some(arr) = chrom_arr.column(index).as_string_opt::<$idx_type>() {
                    for (i, descr) in self
                        .offsets
                        .iter()
                        .copied()
                        .zip(self.descriptions.iter_mut())
                    {
                        let val = arr.value(i);
                        descr.id = val.to_string();
                    }
                    return;
                }
            };
        }
        process!(i64);
        process!(i32);
        panic!(
            "Unsupported data type {:?}",
            chrom_arr.column(index).data_type()
        );
    }

    fn visit_polarity(&mut self, chrom_arr: &StructArray, index: usize) {
        let arr = chrom_arr.column(index);
        macro_rules! downcast_run {
            ($($tp:ty)+) => {
                $(
                    if let Some(array) = arr.as_primitive_opt::<$tp>() {
                        for (i, descr) in self
                            .offsets
                            .iter()
                            .copied()
                            .zip(self.descriptions.iter_mut())
                        {
                            // DELIBERATE DEVIATION (not upstream, as of `93c1982`): a null polarity
                            // is unknown. Upstream reads the value slot under a null, which holds
                            // whatever the decoder left there: a TIC or base-peak trace (no polarity)
                            // stored beside a negative SRM trace read back negative.
                            if array.is_null(i) {
                                descr.polarity = ScanPolarity::Unknown;
                                continue;
                            }
                            let polarity_val = array.value(i);
                            match polarity_val {
                                1 => descr.polarity = ScanPolarity::Positive,
                                -1 => descr.polarity = ScanPolarity::Negative,
                                _ => {
                                    descr.polarity = ScanPolarity::Unknown;
                                }
                            }
                        }
                        return;
                    }
                )+
            };
        }

        downcast_run!(
            Int8Type
            Int16Type
            Int32Type
            Int64Type
        );
    }

    fn visit_chromatogram_type(&mut self, spec_arr: &StructArray, index: usize) {
        let array = spec_arr.column(index);
        for (row, desc) in self.iter_instances() {
            let Some(term) = term_or_literal(array, row) else { continue };
            let kind = term.as_ref().ok()
                .filter(|c| c.controlled_vocabulary == ControlledVocabulary::MS)
                .and_then(|c| match c.accession {
                    // Older writers recorded the SIM/SRM instrument modes.
                    1000472 => Some(ChromatogramType::SelectedIonMonitoringChromatogram),
                    1000473 => Some(ChromatogramType::SelectedReactionMonitoringChromatogram),
                    n => ChromatogramType::from_accession(n),
                });
            if let Some(kind) = kind {
                desc.chromatogram_type = kind;
            } else {
                add_unmapped_term(desc, term);
            }
        }
    }

    pub fn visit(&mut self, chrom_arr: &StructArray) -> usize {
        let names = chrom_arr.column_names();
        let mut visited = vec![false; chrom_arr.num_columns()];
        let key = names.iter().position(|name| *name == "index").expect("chromatogram metadata index");
        self.visit_index(chrom_arr, key);
        visited[key] = true;
        if let Some(id) = names.iter().position(|name| *name == "id") {
            self.visit_id(chrom_arr, id);
            visited[id] = true;
        }

        for (_, (index, colname)) in visited
            .into_iter()
            .zip(names.into_iter().enumerate())
            .filter(|(seen, _)| !seen)
        {
            if let Some(col) = self.metadata_map().traverse::<&str>(&[], colname) {
                if let Some(accession) = col.accession {
                    match accession {
                        curie!(MS:1000465) => self.visit_polarity(chrom_arr, index),
                        curie!(MS:1000626) => self.visit_chromatogram_type(chrom_arr, index), // chromatogram type
                        curie!(MS:1003060) => {} // number of data points
                        _ => self.visit_as_param(chrom_arr, index, Some(col), None),
                    }
                } else {
                    self.visit_as_param(chrom_arr, index, Some(col), None);
                }
            } else {
                match colname {
                    "number_of_auxiliary_arrays" | "auxiliary_arrays" => {}
                    "polarity" => self.visit_polarity(chrom_arr, index),
                    "chromatogram_type" => self.visit_chromatogram_type(chrom_arr, index),
                    "data_processing_ref" | "data_processing_id" => self.visit_processing_id(chrom_arr, index),
                    "parameters" => {
                        self.visit_parameters(chrom_arr, &[]);
                    }
                    _ => {
                        log::trace!("Visited unspecified column {colname}");
                        self.visit_as_param(chrom_arr, index, None, Some(colname));
                    }
                }
            }
        }
        self.offsets.len()
    }
}

#[derive(Default, Debug)]
pub struct AuxiliaryArrayVisitor {
    arrays: Vec<DataArray>,
    unsupported: Vec<bool>,
}

impl AuxiliaryArrayVisitor {
    fn visit_data(&mut self, index: usize, arrays: &StructArray) {
        let column = arrays.column(index);
        for (row, array) in self.arrays.iter_mut().enumerate() {
            if column.is_null(row) {
                continue;
            }
            array.data = if let Some(values) = column.as_list_opt::<i64>() {
                values
                    .value(row)
                    .as_primitive::<UInt8Type>()
                    .values()
                    .to_vec()
            } else if let Some(values) = column.as_list_opt::<i32>() {
                values
                    .value(row)
                    .as_primitive::<UInt8Type>()
                    .values()
                    .to_vec()
            } else if let Some(values) = column.as_binary_opt::<i64>() {
                values.value(row).to_vec()
            } else if let Some(values) = column.as_binary_opt::<i32>() {
                values.value(row).to_vec()
            } else {
                self.unsupported[row] = true;
                log::warn!(
                    "Skipping optional auxiliary array with non-byte payload type {}",
                    column.data_type()
                );
                continue;
            };
        }
    }

    fn visit_name(&mut self, index: usize, arrays: &StructArray) {
        let arr = arrays.column(index);
        let visitor = ParameterVisitor::new(arr.as_struct());
        let params = visitor.build();

        for (i, param) in params.into_iter().enumerate() {
            self.arrays[i].name = match param.curie().and_then(ArrayType::from_accession) {
                Some(ArrayType::NonStandardDataArray { .. }) => {
                    let name = param.value.to_string();
                    ArrayType::nonstandard(if name.is_empty() { param.name } else { name })
                }
                Some(name) => name,
                None => ArrayType::nonstandard(param.name),
            };
        }
    }

    fn visit_data_type(&mut self, index: usize, arrays: &StructArray) {
        let arr = arrays.column(index);
        let visitor = AnyCURIEArray::try_from(arr).unwrap();

        for (i, da) in self.arrays.iter_mut().enumerate() {
            if let Some(dtype) = visitor
                .value(i)
                .and_then(BinaryDataArrayType::from_accession)
            {
                da.dtype = dtype;
            } else {
                self.unsupported[i] = true;
                log::warn!(
                    "Skipping optional auxiliary array with unsupported data type at index {i}"
                );
            }
        }
    }

    fn visit_compression(&mut self, index: usize, arrays: &StructArray) {
        let arr = arrays.column(index);
        let visitor = AnyCURIEArray::try_from(arr).unwrap();

        for (i, da) in self.arrays.iter_mut().enumerate() {
            match visitor
                .value(i)
                .and_then(BinaryCompressionType::from_accession)
            {
                Some(BinaryCompressionType::NoCompression) => {
                    da.compression = BinaryCompressionType::Decoded
                }
                Some(compression) => da.compression = compression,
                None => {
                    self.unsupported[i] = true;
                    log::warn!(
                        "Skipping optional auxiliary array with unsupported compression at index {i}"
                    );
                }
            }
        }
    }

    fn visit_unit(&mut self, index: usize, arrays: &StructArray) {
        let arr = arrays.column(index);
        let visitor = UnitArray::from(arr);

        for (i, da) in self.arrays.iter_mut().enumerate() {
            let val = visitor.value(i);
            da.unit = val;
        }
    }

    fn visit_parameters(&mut self, index: usize, arrays: &StructArray) {
        let arr = arrays.column(index);
        macro_rules! visit_list {
            ($list:expr) => {
                for (array, value) in self.arrays.iter_mut().zip($list.iter()) {
                    if let Some(value) = value {
                        array
                            .params_mut()
                            .extend(ParameterVisitor::new(value.as_struct()).build());
                    }
                }
            };
        }
        if let Some(list) = arr.as_list_opt::<i32>() {
            visit_list!(list);
        } else {
            visit_list!(arr.as_list::<i64>());
        }
    }

    fn visit_data_processing_id(&mut self, index: usize, arrays: &StructArray) {
        let arr = arrays.column(index);
        for (i, da) in self.arrays.iter_mut().enumerate() {
            let id = arr
                .as_string_opt::<i32>()
                .and_then(|ids| ids.is_valid(i).then(|| ids.value(i)))
                .or_else(|| {
                    arr.as_string_opt::<i64>()
                        .and_then(|ids| ids.is_valid(i).then(|| ids.value(i)))
                });
            da.set_data_processing_reference(id.map(Into::into));
        }
    }

    pub fn visit(mut self, arrays: &StructArray) -> Vec<DataArray> {
        let filtered;
        let arrays = if arrays.null_count() > 0 {
            let valid = arrow::compute::is_not_null(arrays).unwrap();
            filtered = arrow::compute::filter(arrays, &valid).unwrap();
            filtered.as_struct()
        } else {
            arrays
        };
        let n = arrays.len();
        self.arrays.resize(n, Default::default());
        self.unsupported.resize(n, false);
        let column_names = arrays.column_names();
        for (index, col_name) in column_names.iter().enumerate() {
            match *col_name {
                "data" => {
                    self.visit_data(index, arrays);
                }
                "name" => {
                    self.visit_name(index, arrays);
                }
                "data_type" => {
                    self.visit_data_type(index, arrays);
                }
                "compression" => {
                    self.visit_compression(index, arrays);
                }
                "unit" => {
                    self.visit_unit(index, arrays);
                }
                "parameters" => {
                    self.visit_parameters(index, arrays);
                }
                "data_processing_ref" | "data_processing_id" => {
                    self.visit_data_processing_id(index, arrays);
                }
                _ => {}
            }
        }

        self.arrays
            .into_iter()
            .zip(self.unsupported)
            .filter_map(|(mut array, unsupported)| {
                if unsupported {
                    return None;
                }
                if array.compression != BinaryCompressionType::Decoded {
                    // mzPeak stores raw compressed bytes. mzdata uses the Base64 form read from mzML.
                    array.data = base64_simd::STANDARD.encode_type::<Vec<u8>>(&array.data);
                }
                Some(array)
            })
            .collect()
    }
}

#[cfg(test)]
mod scalar_mobility_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn ramps_extensions_and_unspecified_types_preserve_the_measurement() {
        let encoded: ArrayRef = Arc::new(LargeStringArray::from(vec![
            Some("MS:1003450"), Some("MS:1003451"), Some("EXAMPLE:0000088"), None,
        ]));
        let types = AnyCURIEArray::try_from(&encoded).unwrap();
        for (row, term) in [curie!(MS:1003450), curie!(MS:1003451)].into_iter().enumerate() {
            let param = scalar_mobility_param(&types, row, -45.5);
            assert_eq!(param.curie(), Some(term));
            assert_eq!(param.unit, Unit::Volt);
            assert_eq!(param.to_f64().unwrap(), -45.5);
        }
        let p = scalar_mobility_param(&types, 2, 0.125);
        let binding = crate::param::LiteralCvParam::decode_name(p.name()).unwrap();
        assert_eq!(binding.accession.as_deref(), Some("EXAMPLE:0000088"));
        assert_eq!(p.to_f64().unwrap(), 0.125);
        let unspecified = scalar_mobility_param(&types, 3, 0.0);
        assert!(unspecified.curie().is_none());
        assert_eq!(unspecified.to_f64().unwrap(), 0.0);
    }
}

#[cfg(test)]
mod promoted_parameter_tests {
    use super::*;
    use arrow::array::{Int8Array, ListArray, UInt64Array};
    use arrow::datatypes::{Field, Int16Type};
    use std::sync::Arc;

    #[test]
    fn chromatogram_keys_are_read_by_name_after_reordering() {
        let arrays: Vec<(&str, ArrayRef)> = vec![
            ("opt_sensor", Arc::new(Int8Array::from(vec![6]))),
            ("id", Arc::new(StringArray::from(vec!["trace-seven"]))),
            ("index", Arc::new(UInt64Array::from(vec![7]))),
        ];
        let table = StructArray::from(arrays.into_iter().map(|(n, a)| (Arc::new(Field::new(n, a.data_type().clone(), false)), a)).collect::<Vec<_>>());
        let mut traces = [ChromatogramDescription::default()];
        MzChromatogramBuilder::new(&mut traces, &MetadataMapping::default(), 0).visit(&table);
        assert_eq!(traces[0].id, "trace-seven");
        assert_eq!(traces[0].index, 7);
        assert_eq!(traces[0].params()[0].to_i64().unwrap(), 6);
    }

    #[test]
    fn foreign_trace_type_with_an_ms_numeric_suffix_is_preserved() {
        let array: ArrayRef = Arc::new(StringArray::from(vec!["FUTURE:1000235"]));
        let table = StructArray::from(vec![(Arc::new(Field::new("chromatogram_type", DataType::Utf8, false)), array)]);
        let mut descriptions = [ChromatogramDescription::default()];
        let initial = descriptions[0].chromatogram_type;
        let mapping = MetadataMapping::default();
        let mut visitor = MzChromatogramBuilder::new(&mut descriptions, &mapping, 0);
        visitor.offsets = vec![0];
        visitor.visit_chromatogram_type(&table, 0);
        assert_eq!(descriptions[0].chromatogram_type, initial);
        let literal = crate::param::LiteralCvParam::decode_name(&descriptions[0].params()[0].name).unwrap();
        assert_eq!(literal.accession.as_deref(), Some("FUTURE:1000235"));
    }

    #[test]
    fn foreign_promoted_metadata_preserves_nested_nulls_and_integer_ranges() {
        let list = ListArray::from_iter_primitive::<Int16Type, _, _>([Some(vec![Some(-2), None, Some(4)])]);
        let arrays: Vec<(&str, ArrayRef)> = vec![
            ("source_index", Arc::new(UInt64Array::from(vec![1]))),
            ("opt_counts", Arc::new(list)),
            ("opt_status", Arc::new(Int8Array::from(vec![-99]))),
            ("opt_big", Arc::new(UInt64Array::from(vec![u64::MAX]))),
        ];
        let table = StructArray::from(arrays.into_iter().map(|(n, a)| (Arc::new(Field::new(n, a.data_type().clone(), false)), a)).collect::<Vec<_>>());
        let mut scans = [Indexed(0, ScanEvent::default())];
        MzScanVisitor::new(&mut scans, &MetadataMapping::default(), 0, vec![0]).visit(&table);
        let params = scans[0].1.params();
        let value = |name: &str| &params.iter().find(|p| p.name == name).unwrap().value;
        assert_eq!(*value("opt_counts"), mzdata::params::Value::String("[-2,null,4]".into()));
        assert_eq!(*value("opt_status"), mzdata::params::Value::Int(-99));
        assert_eq!(*value("opt_big"), mzdata::params::Value::String(u64::MAX.to_string()));
    }
}

#[cfg(test)]
mod marker_and_scan_unit_tests {
    use arrow::array::UInt64Array;
    use std::sync::Arc;

    use arrow::datatypes::{Field, Fields};

    use super::*;
    use crate::param::{LiteralCvParam, PathOrCURIE};

    fn literal_accessions(params: &[mzdata::Param]) -> Vec<String> {
        params
            .iter()
            .filter_map(|p| LiteralCvParam::decode_name(&p.name)?.accession)
            .collect()
    }

    #[test]
    fn spectrum_terms_keep_unknown_values_as_params() {
        let spec_arr = StructArray::from(vec![
            (
                Arc::new(Field::new("index", DataType::UInt64, false)),
                Arc::new(UInt64Array::from(vec![0, 1, 2, 3])) as ArrayRef,
            ),
            (
                Arc::new(Field::new("spectrum_type", DataType::Utf8, true)),
                Arc::new(StringArray::from(vec![
                    Some("MS:1000580"),
                    Some("PRIDE:1000579"),
                    Some("FOO:0000001"),
                    None,
                ])) as ArrayRef,
            ),
            (
                Arc::new(Field::new("mz_signal_continuity", DataType::LargeUtf8, true)),
                Arc::new(LargeStringArray::from(vec![
                    Some("MS:1000127"),
                    Some("MS:1000128"),
                    Some("FOO:0000002"),
                    None,
                ])) as ArrayRef,
            ),
        ]);
        let mut descriptions = vec![SpectrumDescription::default(); 4];
        descriptions[0].set_spectrum_type(SpectrumType::MS1Spectrum);
        let mapping = MetadataMapping::from(Vec::new());
        // Visiting twice shows that preserved terms are not duplicated.
        for _ in 0..2 {
            MzSpectrumVisitor::new(&mut descriptions, &mapping, 0).visit(&spec_arr);
        }

        assert_eq!(descriptions[0].spectrum_type(), Some(SpectrumType::MSnSpectrum));
        assert_eq!(descriptions[0].params().len(), 1);
        assert_eq!(descriptions[0].signal_continuity, mzdata::spectrum::SignalContinuity::Centroid);

        assert_eq!(descriptions[1].spectrum_type(), None);
        assert_eq!(descriptions[1].params().len(), 1);
        assert_eq!(
            descriptions[1].params()[0].curie(),
            Some(ControlledVocabulary::PRIDE.curie(1000579))
        );
        assert_eq!(descriptions[1].signal_continuity, mzdata::spectrum::SignalContinuity::Profile);

        assert_eq!(descriptions[2].spectrum_type(), None);
        assert_eq!(descriptions[2].signal_continuity, mzdata::spectrum::SignalContinuity::Unknown);
        assert_eq!(literal_accessions(descriptions[2].params()), ["FOO:0000001", "FOO:0000002"]);

        assert!(descriptions[3].params().is_empty());
    }

    #[test]
    fn legacy_spectrum_type_struct_checks_namespace() {
        let curies = StructArray::new(
            Fields::from(vec![
                Field::new("cv_id", DataType::UInt8, true),
                Field::new("accession", DataType::UInt32, true),
            ]),
            vec![
                Arc::new(UInt8Array::from(vec![1, 2])) as ArrayRef,
                Arc::new(UInt32Array::from(vec![1000580, 1000579])) as ArrayRef,
            ],
            None,
        );
        let spec_arr = StructArray::from(vec![
            (
                Arc::new(Field::new("index", DataType::UInt64, false)),
                Arc::new(UInt64Array::from(vec![0, 1])) as ArrayRef,
            ),
            (
                Arc::new(Field::new("spectrum_type", curies.data_type().clone(), true)),
                Arc::new(curies) as ArrayRef,
            ),
        ]);
        let mut descriptions = vec![SpectrumDescription::default(); 2];
        let mapping = MetadataMapping::from(Vec::new());
        MzSpectrumVisitor::new(&mut descriptions, &mapping, 0).visit(&spec_arr);

        assert_eq!(descriptions[0].spectrum_type(), Some(SpectrumType::MSnSpectrum));
        assert_eq!(descriptions[1].spectrum_type(), None);
        assert_eq!(descriptions[1].params()[0].curie(), Some(curie!(UO:1000579)));
    }

    fn scan_start_times(unit: PathOrCURIE, units: Option<ArrayRef>) -> Vec<f64> {
        let mut columns = vec![
            (
                Arc::new(Field::new("source_index", DataType::UInt64, false)),
                Arc::new(UInt64Array::from(vec![0, 1, 2, 3, 4])) as ArrayRef,
            ),
            (
                Arc::new(Field::new("scan_start_time", DataType::Float64, true)),
                Arc::new(Float64Array::from(vec![
                    Some(2.0),
                    Some(120.0),
                    Some(1.5),
                    Some(60000.0),
                    None,
                ])) as ArrayRef,
            ),
        ];
        if let Some(units) = units {
            columns.push((
                Arc::new(Field::new("scan_start_time_unit", units.data_type().clone(), true)),
                units,
            ));
        }
        let spec_arr = StructArray::from(columns);
        let mapping = MetadataMapping::from(vec![
            MetadataColumn::new(
                "scan start time".into(),
                vec!["scan_start_time".into()],
                Some(curie!(MS:1000016)),
            )
            .with_unit(unit),
        ]);
        let mut descriptions = vec![Indexed::<ScanEvent>::default(); 5];
        for d in descriptions.iter_mut() {
            d.1.start_time = -1.0;
        }
        MzScanVisitor::new(&mut descriptions, &mapping, 0, Vec::new()).visit(&spec_arr);
        descriptions.into_iter().map(|d| d.1.start_time).collect()
    }

    #[test]
    fn scan_start_time_uses_per_row_units() {
        let units: ArrayRef = Arc::new(StringArray::from(vec![
            Some("UO:0000031"),
            Some("UO:0000010"),
            None,
            Some("UO:0000028"),
            Some("UO:0000010"),
        ]));
        let path = PathOrCURIE::Path(vec!["scan_start_time_unit".into()]);
        // A row without a unit is read in minutes; a null time, one the scan does not state, reads
        // as NaN (not mzdata's default 0).
        let same = |got: Vec<f64>, want: [f64; 5]| {
            assert_eq!(got.len(), 5);
            for (g, w) in got.iter().zip(want) {
                assert!(g == &w || (g.is_nan() && w.is_nan()), "{got:?} != {want:?}");
            }
        };
        same(scan_start_times(path, Some(units)), [2.0, 2.0, 1.5, 1.0, f64::NAN]);

        let seconds = PathOrCURIE::CURIE(curie!(UO:0000010));
        same(scan_start_times(seconds, None), [2.0 / 60.0, 2.0, 1.5 / 60.0, 1000.0, f64::NAN]);
        same(scan_start_times(PathOrCURIE::None, None), [2.0, 120.0, 1.5, 60000.0, f64::NAN]);
    }
}
