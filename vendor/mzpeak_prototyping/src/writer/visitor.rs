use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    sync::Arc,
};

use arrow::{
    array::{
        ArrayBuilder, ArrayRef, AsArray, BooleanBuilder, Float32Builder, Float64Builder,
        Int8Builder, Int32Builder, Int64Builder, LargeListBuilder, LargeStringBuilder, NullBuilder,
        StringBuilder, StructArray, UInt8Builder, UInt32Builder, UInt64Builder,
    },
    datatypes::{DataType, Field, FieldRef, Schema, SchemaRef},
};
use mzdata::{
    Param, curie,
    meta::DissociationMethodTerm,
    params::{CURIE, CVTraversal, Unit},
    prelude::*,
    spectrum::{
        ArrayType, Chromatogram, RefPeakDataLevel, ScanPolarity, SignalContinuity,
        SpectrumDescription,
    },
};

use crate::{
    constants::{CHROMATOGRAM, PRECURSOR, SCAN, SELECTED_ION, SPECTRUM},
    param::{MetadataColumn, MZP_IM_WINDOW_LOWER, MZP_IM_WINDOW_UPPER},
    spectrum::AuxiliaryArray,
    writer::{base::EntryMetadataDerivedFromData, builder::SpectrumFieldVisitors},
};

fn append_processing_reference(builder: &mut LargeStringBuilder, params: &[Param]) {
    use mzdata::params::ParamValue;
    let id = params.iter().find(|p| p.accession.is_none() && p.name == crate::param::ENTITY_PROCESSING_PARAM);
    builder.append_option(id.map(|p| p.value.as_str()));
}

pub trait VisitorBase: Debug {
    /// Whether this visitor will be flattened into the enclosing group or stored as a group node itself
    fn flatten(&self) -> bool {
        false
    }

    /// Get the list of top-level fields for this visitor
    fn fields(&self) -> Vec<FieldRef>;

    /// Convert [`Self::fields`] into a [`SchemaRef`]
    fn schema(&self) -> SchemaRef {
        Arc::new(Schema::new(self.fields()))
    }

    /// Append nulls to all the columns
    fn append_null(&mut self);

    /// Convert [`Self::fields`] into a [`DataType::Struct`]
    fn as_struct_type(&self) -> DataType {
        DataType::Struct(self.fields().into())
    }

    /// Get metadata mappings for the columns of this visitor
    fn map_metadata_columns(&self) -> Vec<MetadataColumn>;
}

macro_rules! metacol {
    ($name:literal, $path:expr, $accession:expr) => {
        MetadataColumn::new(
            $name.into(),
            $path.into_iter().map(|v| v.into()).collect(),
            Some($accession),
        )
    };
    ($name:literal, $path:expr, $accession:expr, $unit:expr) => {
        MetadataColumn::new(
            $name.into(),
            $path.into_iter().map(|v| v.into()).collect(),
            Some($accession),
        )
        .with_unit($unit.to_curie().unwrap())
    };
}

macro_rules! finish_extra {
    ($self:ident, $arrays:ident) => {
        for e in $self.extra.iter_mut() {
            if e.flatten() {
                let arr = e.finish();
                let arr = arr.as_struct();
                $arrays.extend_from_slice(arr.columns());
            } else {
                $arrays.push(e.finish());
            }
        }
    };
}

macro_rules! finish_cloned_extra {
    ($self:ident, $arrays:ident) => {
        for e in $self.extra.iter() {
            if e.flatten() {
                let arr = e.finish_cloned();
                let arr = arr.as_struct();
                $arrays.extend_from_slice(arr.columns());
            } else {
                $arrays.push(e.finish_cloned());
            }
        }
    };
}

/// A set of shared behaviors for consuming references of a type and building an Arrow (sub-)structure from them
pub trait StructVisitor<T>: VisitorBase {
    /// Visit an instance of `T` and append its relevant values to columns.
    fn append_value(&mut self, item: &T) -> bool;

    /// As [`Self::append_value`] but calls [`VisitorBase::append_null`] if `item` is `None`
    fn append_option(&mut self, item: Option<&T>) -> bool {
        if let Some(item) = item {
            self.append_value(item)
        } else {
            self.append_null();
            false
        }
    }

    /// Report a [`CURIE`] that has been handled by this visitor and should not be handled again
    /// later, if applicable.
    fn associated_curie_to_skip(&self) -> Option<CURIE> {
        None
    }
}

/// An intersection of [`StructVisitor`], [`VisitorBase`], and [`arrow::array::ArrayBuilder`]
pub trait StructVisitorBuilder<T>: StructVisitor<T> + ArrayBuilder + VisitorBase {}

impl<T, U> StructVisitorBuilder<T> for U where U: StructVisitor<T> + ArrayBuilder {}

macro_rules! field {
    ($name:expr, $typeexpr:expr) => {
        Arc::new(Field::new($name, $typeexpr, true))
    };
    ($name:expr, $typeexpr:expr, $nullable:expr) => {
        Arc::new(Field::new($name, $typeexpr, $nullable))
    };
}

macro_rules! finish_it {
    ($builder:expr) => {
        Arc::new($builder.finish()) as ArrayRef
    };
}

macro_rules! finish_cloned {
    ($builder:expr) => {
        Arc::new($builder.finish_cloned()) as ArrayRef
    };
}

macro_rules! anyways {
    () => {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }

        fn into_box_any(self: Box<Self>) -> Box<dyn std::any::Any> {
            self
        }
    };
}

/// Inflect a controlled vocabulary term to a Parquet-compatible column name.
///
/// This involves `${cv}_${accession}_${formatted_name}` where formatted name
/// is the name of the term with all non alphanumeric characters are replaced
/// with '_'.
pub fn inflect_cv_term_to_column_name(curie: CURIE, name: &str, unit: Option<CURIE>) -> String {
    let cv_part = crate::param::curie_to_string(&curie).replace(":", "_");
    let mut buffer = String::with_capacity(name.len() + cv_part.len() + 5);
    buffer.push_str("opt_");
    buffer.push_str(&cv_part);
    buffer.push('_');
    for c in name.replace("m/z", "mz").chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            buffer.push(c);
        } else {
            buffer.push('_');
        }
    }
    if let Some(unit) = unit {
        buffer.push_str("_unit_");
        buffer.push_str(unit.to_string().replace(":", "_").as_str());
    }
    buffer
}

/// An imaging position column under the imaging profile's name (`position_x`, …) rather than the inflected one.
fn imaging_position(curie: CURIE, term: &str, column: &str) -> CustomBuilderFromParameter {
    let mut v = CustomBuilderFromParameter::from_spec(curie, term, DataType::UInt32);
    v.field = Arc::new(v.field.as_ref().clone().with_name(column));
    v
}

/// A [`StructVisitor`] that will match an [`mzdata::Param`] by [`CURIE`]
/// and map it to a new column, and then prevent the same `CURIE` from being
/// reused again elsewhere for that object.
pub struct CustomBuilderFromParameter {
    accession: CURIE,
    name: String,
    value: Box<dyn ArrayBuilder>,
    field: FieldRef,
    unit: Option<CURIEBuilder>,
    fixed_unit: Option<Unit>,
    term_marker: bool,
}

impl Debug for CustomBuilderFromParameter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomBuilderFromParameter")
            .field("accession", &self.accession)
            .field("value", &"...")
            .field("field", &self.field)
            .field("unit", if self.unit.is_some() { &"yes" } else { &"no" })
            .field("term_marker", &self.term_marker)
            .finish()
    }
}

impl CustomBuilderFromParameter {
    /// Declare that the column has a separate unit column, not a single shared unit encoded in the metadata mapping
    pub fn with_unit_field(mut self) -> Self {
        self.unit = Some(CURIEBuilder::default());
        self
    }

    /// Declare a constant unit for the column
    pub fn with_unit_fixed(mut self, unit: Option<CURIE>) -> CustomBuilderFromParameter {
        self.fixed_unit = unit.as_ref().map(Unit::from_curie);
        self
    }

    /// Set the name of the column
    pub fn with_name(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self.field = Arc::new(self.field.as_ref().clone().with_name(name));
        self
    }

    /// The [`CURIE`] of the [`Param`] this matches.
    pub fn accession(&self) -> CURIE {
        self.accession
    }

    pub fn from_spec_param_marker(curie: CURIE, name: &str) -> Self {
        let mut this = Self::from_spec(curie, name, DataType::Boolean);
        this.term_marker = true;
        this
    }

    /// Create a new [`CustomBuilderFromParameter`] for the specified CURIE with the requested Arrow [`DataType`]
    pub fn from_spec(curie: CURIE, name: &str, dtype: DataType) -> Self {
        let original_name = name.to_string();
        let name = inflect_cv_term_to_column_name(curie, name, None);
        let field = field!(name, dtype.clone());
        let unit = None;
        match dtype {
            DataType::Null => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(NullBuilder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::Boolean => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(BooleanBuilder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::Int64 => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(Int64Builder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::UInt32 => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(UInt32Builder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::Int32 => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(Int32Builder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::Float64 => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(Float64Builder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::Float32 => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(Float32Builder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            DataType::LargeUtf8 | DataType::Utf8 => Self {
                accession: curie,
                name: original_name,
                field,
                value: Box::new(LargeStringBuilder::new()),
                unit,
                fixed_unit: None,
                term_marker: false,
            },
            _ => unimplemented!("{dtype:?} is not supported by CustomBuilderFromParameter"),
        }
    }

    /// Check if this column was created as a "term marker" that is `true` when the [`Param`]
    /// is present, false otherwise.
    pub fn term_marker(&self) -> bool {
        self.term_marker
    }
}

impl VisitorBase for CustomBuilderFromParameter {
    fn flatten(&self) -> bool {
        self.unit.is_some()
    }

    fn fields(&self) -> Vec<FieldRef> {
        if let Some(unit) = self.unit.as_ref() {
            vec![
                self.field.clone(),
                field!(format!("{}_unit", self.field.name()), unit.as_struct_type()),
            ]
        } else {
            vec![self.field.clone()]
        }
    }

    fn append_null(&mut self) {
        if let Some(unit) = self.unit.as_mut() {
            unit.append_null();
        }

        match self.field.data_type() {
            DataType::Null => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<NullBuilder>()
                    .unwrap()
                    .append_empty_value();
            }
            DataType::Boolean => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<BooleanBuilder>()
                    .unwrap()
                    .append_null();
            }
            DataType::Int32 => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<Int32Builder>()
                    .unwrap()
                    .append_null();
            }
            DataType::UInt32 => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<UInt32Builder>()
                    .unwrap()
                    .append_null();
            }
            DataType::Int64 => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<Int64Builder>()
                    .unwrap()
                    .append_null();
            }
            DataType::Float32 => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<Float32Builder>()
                    .unwrap()
                    .append_null();
            }
            DataType::Float64 => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<Float64Builder>()
                    .unwrap()
                    .append_null();
            }
            DataType::LargeUtf8 | DataType::Utf8 => {
                self.value
                    .as_any_mut()
                    .downcast_mut::<LargeStringBuilder>()
                    .unwrap()
                    .append_null();
            }
            _ => panic!("Unsupported value type {:?}", self.field.data_type()),
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut columns = Vec::new();
        let f = MetadataColumn::new(
            self.name.clone(),
            vec![self.field.name().to_string()],
            Some(self.accession()),
        )
        .with_term_marker(self.term_marker);
        if self.unit.is_some() {
            columns.push(f.with_unit(vec![format!("{}_unit", self.field.name())]));
            columns.push(MetadataColumn::new(
                self.name.clone() + " unit",
                vec![format!("{}_unit", self.field.name())],
                None,
            ));
        } else if let Some(unit) = self.fixed_unit.and_then(|u| u.to_curie()) {
            columns.push(f.with_unit(unit));
        } else {
            columns.push(f);
        }
        columns
    }
}

impl<T> StructVisitor<T> for CustomBuilderFromParameter
where
    T: ParamDescribed,
{
    fn append_value(&mut self, item: &T) -> bool {
        if let Some(val) = item.get_param_by_curie(&self.accession) {
            match self.field.data_type() {
                DataType::Null => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<NullBuilder>()
                        .unwrap()
                        .append_empty_value();
                }
                DataType::Boolean => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<BooleanBuilder>()
                        .unwrap()
                        .append_option(if self.term_marker {
                            val.curie().as_ref().map(|v| *v == self.accession)
                        } else {
                            val.to_bool().ok()
                        });
                }
                DataType::UInt32 => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<UInt32Builder>()
                        .unwrap()
                        .append_option(val.to_u64().ok().and_then(|v| v.try_into().ok()));
                }
                DataType::Int32 => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<Int32Builder>()
                        .unwrap()
                        .append_option(val.to_i32().ok().and_then(|v| v.try_into().ok()));
                }
                DataType::Int64 => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<Int64Builder>()
                        .unwrap()
                        .append_option(val.to_i64().ok());
                }
                DataType::Float64 => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<Float64Builder>()
                        .unwrap()
                        .append_option(val.to_f64().ok());
                }
                DataType::Float32 => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<Float32Builder>()
                        .unwrap()
                        .append_option(val.to_f32().ok());
                }
                DataType::LargeUtf8 | DataType::Utf8 => {
                    self.value
                        .as_any_mut()
                        .downcast_mut::<LargeStringBuilder>()
                        .unwrap()
                        .append_option(if val.is_empty() {
                            None
                        } else {
                            Some(val.value().to_string())
                        });
                }
                _ => panic!("Unsupported value type {:?}", self.field.data_type()),
            }

            if let Some(unit) = self.unit.as_mut() {
                unit.append_option(val.unit().to_curie().as_ref());
            }

            true
        } else {
            self.append_null();
            false
        }
    }

    fn associated_curie_to_skip(&self) -> Option<CURIE> {
        Some(self.accession)
    }
}

impl ArrayBuilder for CustomBuilderFromParameter {
    anyways!();

    fn len(&self) -> usize {
        self.value.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();
        if let Some(unit) = self.unit.as_mut() {
            let arrays = vec![finish_it!(self.value), unit.finish()];
            Arc::new(StructArray::new(fields.into(), arrays, None))
        } else {
            self.value.finish()
        }
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        if let Some(unit) = self.unit.as_ref() {
            let arrays = vec![finish_cloned!(self.value), unit.finish_cloned()];
            Arc::new(StructArray::new(fields.into(), arrays, None))
        } else {
            self.value.finish_cloned()
        }
    }
}

#[derive(Debug)]
pub struct CustomBuilderFromParameterDerived {
    accession: CURIE,
    name: String,
    field: Arc<Field>,
    value: CURIEBuilder,
    last: Option<CURIE>,
    terms_to_match: HashSet<CURIE>,
}

impl ArrayBuilder for CustomBuilderFromParameterDerived {
    fn len(&self) -> usize {
        self.value.len()
    }

    fn finish(&mut self) -> ArrayRef {
        self.value.finish()
    }

    fn finish_cloned(&self) -> ArrayRef {
        self.value.finish_cloned()
    }

    anyways!();
}

impl CustomBuilderFromParameterDerived {
    pub fn from_spec(curie: CURIE, name: &str) -> Self {
        Self::from(CustomBuilderFromParameter::from_spec(
            curie,
            name,
            DataType::LargeUtf8,
        ))
    }

    pub fn accession(&self) -> CURIE {
        self.accession
    }

    pub fn terms_to_match(&self) -> &HashSet<CURIE> {
        &self.terms_to_match
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Set the name of the column
    pub fn with_field_name(mut self, name: &str) -> Self {
        self.field = Arc::new(self.field.as_ref().clone().with_name(name));
        self
    }
}

impl VisitorBase for CustomBuilderFromParameterDerived {
    fn flatten(&self) -> bool {
        false
    }

    fn fields(&self) -> Vec<FieldRef> {
        vec![self.field.clone()]
    }

    fn append_null(&mut self) {
        self.last = None;
        self.value.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let f = MetadataColumn::new(
            self.name.clone(),
            vec![self.field.name().to_string()],
            Some(self.accession()),
        );
        vec![f]
    }
}

impl<T> StructVisitor<T> for CustomBuilderFromParameterDerived
where
    T: ParamDescribed,
{
    fn append_value(&mut self, item: &T) -> bool {
        self.last = None;
        for param in item.params() {
            if let Some(id) = param.curie().as_ref() {
                if self.terms_to_match.contains(id) {
                    self.value.append_value(id);
                    self.last = Some(*id);
                    return true;
                }
            }
        }
        self.append_null();
        return false;
    }

    fn associated_curie_to_skip(&self) -> Option<CURIE> {
        self.last
    }
}

impl From<CustomBuilderFromParameter> for CustomBuilderFromParameterDerived {
    fn from(builder: CustomBuilderFromParameter) -> Self {
        let cv = mzdata::params::MSVocabulary::init();
        let mut children_to_match = HashSet::new();
        if let Some(term) = cv.get_by_index(&builder.accession) {
            children_to_match = cv
                .children_of_recursive(term.curie())
                .into_iter()
                .map(|v| v.0)
                .collect();
        }
        Self {
            name: builder.name,
            accession: builder.accession,
            field: Arc::new(Arc::unwrap_or_clone(builder.field).with_data_type(DataType::Utf8)),
            value: Default::default(),
            last: None,
            terms_to_match: children_to_match,
        }
    }
}

/// A column that encodes [`CURIE`] as strings
#[derive(Debug, Default)]
pub struct CURIEBuilder(StringBuilder);

impl VisitorBase for CURIEBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![field!("accession", DataType::Utf8)]
    }

    fn append_null(&mut self) {
        self.0.append_null();
    }

    fn as_struct_type(&self) -> DataType {
        DataType::Utf8
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl StructVisitor<mzdata::params::CURIE> for CURIEBuilder {
    fn append_value(&mut self, item: &mzdata::params::CURIE) -> bool {
        // NOT `to_string()`: mzdata's Display PANICS on an `Unknown` CV, which is exactly how this
        // crate represents its provisional `MZP:` terms (see `param::curie_to_string`). Writing one
        // through the plain Display aborted the conversion.
        let item = crate::param::curie_to_string(item);
        self.0.append_value(&item);
        true
    }
}

impl StructVisitor<&str> for CURIEBuilder {
    fn append_value(&mut self, item: &&str) -> bool {
        let val: mzdata::params::CURIE = item.parse().unwrap();
        self.append_value(&val)
    }
}

impl ArrayBuilder for CURIEBuilder {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn finish(&mut self) -> ArrayRef {
        Arc::new(self.0.finish())
    }

    fn finish_cloned(&self) -> ArrayRef {
        Arc::new(self.0.finish_cloned())
    }

    anyways!();
}

/// Writes parameter scalars and the Draft 6 JSON representation of unpromoted lists.
#[derive(Debug, Default)]
pub struct ParamValueBuilder {
    integer: Int64Builder,
    float: Float64Builder,
    boolean: BooleanBuilder,
    string: LargeStringBuilder,
}

impl VisitorBase for ParamValueBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let fields = vec![
            Arc::new(Field::new("integer", DataType::Int64, true)),
            Arc::new(Field::new("float", DataType::Float64, true)),
            Arc::new(Field::new("string", DataType::LargeUtf8, true)),
            Arc::new(Field::new("boolean", DataType::Boolean, true)),
        ];
        fields
    }

    fn append_null(&mut self) {
        self.boolean.append_null();
        self.integer.append_null();
        self.string.append_null();
        self.float.append_null();

    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl StructVisitor<mzdata::params::Value> for ParamValueBuilder {
    fn append_value(&mut self, item: &mzdata::params::Value) -> bool {
        match item {
            mzdata::params::Value::String(v) => {
                self.string.append_value(v);
                self.integer.append_null();
                self.float.append_null();
                self.boolean.append_null();
                true
            }
            mzdata::params::Value::Float(v) => {
                self.string.append_null();
                self.integer.append_null();
                self.float.append_value(*v);
                self.boolean.append_null();
                true
            }
            mzdata::params::Value::Int(v) => {
                self.string.append_null();
                self.integer.append_value(*v);
                self.float.append_null();
                self.boolean.append_null();
                true
            }
            mzdata::params::Value::Boolean(v) => {
                self.string.append_null();
                self.integer.append_null();
                self.float.append_null();
                self.boolean.append_value(*v);
                true
            }
            mzdata::params::Value::Empty => {
                self.string.append_null();
                self.integer.append_null();
                self.float.append_null();
                self.boolean.append_null();
                true
            }
            mzdata::params::Value::List(_) | mzdata::params::Value::Buffer(_) => {
                let json = crate::param::value_ref_to_serde_json_value(item.into());
                self.string.append_value(json.to_string());
                self.integer.append_null();
                self.float.append_null();
                self.boolean.append_null();
                true
            }
        }
    }
}

impl ArrayBuilder for ParamValueBuilder {
    fn len(&self) -> usize {
        self.string.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(self.integer.finish()),
            Arc::new(self.float.finish()),
            Arc::new(self.string.finish()),
            Arc::new(self.boolean.finish()),
        ];
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(self.integer.finish_cloned()),
            Arc::new(self.float.finish_cloned()),
            Arc::new(self.string.finish_cloned()),
            Arc::new(self.boolean.finish_cloned()),
        ];
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self as &dyn std::any::Any
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self as &mut dyn std::any::Any
    }

    fn into_box_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self as Box<dyn std::any::Any>
    }
}

/// A builder for [`mzdata::params::Param`]-like types
#[derive(Debug, Default)]
pub struct ParamBuilder {
    value: ParamValueBuilder,
    curie: CURIEBuilder,
    name: LargeStringBuilder,
    unit: CURIEBuilder,
}

impl VisitorBase for ParamBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!("value", self.value.as_struct_type()),
            field!("accession", self.curie.as_struct_type()),
            field!("name", DataType::LargeUtf8),
            field!("unit", self.unit.as_struct_type()),
        ]
    }

    fn append_null(&mut self) {
        self.value.append_null();
        self.curie.append_null();
        self.name.append_null();
        self.unit.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl StructVisitor<mzdata::Param> for ParamBuilder {
    fn append_value(&mut self, item: &mzdata::Param) -> bool {
        if let Some(literal) = crate::param::LiteralCvParam::decode_name(item.name()) {
            match literal.accession.as_deref().and_then(crate::param::obsolete_accession) {
                Some(Some((term, name))) => {
                    self.curie.0.append_value(crate::param::curie_to_string(&term));
                    self.name.append_value(name);
                }
                Some(None) => {
                    self.curie.0.append_null();
                    self.name.append_value(literal.name);
                }
                None => {
                    self.curie.0.append_option(literal.accession.as_deref());
                    self.name.append_value(literal.name);
                }
            }
            self.unit.0.append_option(literal.unit.as_deref());
        } else {
            let curie = item.curie();
            // An obsolete term as its replacement, or as a user parameter (census 2026-12-03).
            let (curie, replaced) = match curie.as_ref().and_then(crate::param::obsolete_term) {
                Some(Some((term, name))) => (Some(term), Some(name)),
                Some(None) => (None, None),
                None => (curie, None),
            };
            self.curie.append_option(curie.as_ref());
            // VENDORED PATCH (Draft 6 param.md:14): the vocabulary's current name for the accession.
            let current = curie.and_then(|c| crate::param::current_cv_name(&c, item.name()));
            self.name.append_value(replaced.or(current.as_deref()).unwrap_or(item.name()));
            self.unit.append_option(item.unit.to_curie().as_ref());
        }
        self.value.append_value(&item.value)
    }
}

impl StructVisitor<crate::reader::ProductParameter> for ParamBuilder {
    fn append_value(&mut self, item: &crate::reader::ProductParameter) -> bool {
        let parsed = item.accession.as_deref().and_then(|a| crate::param::parse_curie(a).ok());
        let obsolete = parsed.as_ref().and_then(crate::param::obsolete_term);
        let replaced = obsolete.flatten().map(|(term, name)| (crate::param::curie_to_string(&term), name));
        let accession = match (&obsolete, &replaced) {
            (Some(_), Some((term, _))) => Some(term.as_str()),
            (Some(_), None) => None,
            (None, _) => item.accession.as_deref(),
        };
        self.curie.0.append_option(accession);
        let current = parsed.filter(|_| obsolete.is_none())
            .and_then(|c| crate::param::current_cv_name(&c, &item.name));
        self.name.append_value(replaced.as_ref().map(|r| r.1).or(current.as_deref()).unwrap_or(&item.name));
        self.unit.0.append_option(item.unit.as_deref());
        let param: mzdata::Param = crate::param::MetaParam {
            value: item.value.clone(),
            ..Default::default()
        }.into();
        self.value.append_value(&param.value)
    }
}

impl ArrayBuilder for ParamBuilder {
    fn len(&self) -> usize {
        self.name.len()
    }

    fn finish(&mut self) -> ArrayRef {
        Arc::new(StructArray::new(
            self.fields().into(),
            vec![
                self.value.finish(),
                self.curie.finish(),
                Arc::new(self.name.finish()),
                self.unit.finish(),
            ],
            None,
        ))
    }

    fn finish_cloned(&self) -> ArrayRef {
        Arc::new(StructArray::new(
            self.fields().into(),
            vec![
                self.value.finish_cloned(),
                self.curie.finish_cloned(),
                Arc::new(self.name.finish_cloned()),
                self.unit.finish_cloned(),
            ],
            None,
        ))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self as &dyn std::any::Any
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self as &mut dyn std::any::Any
    }

    fn into_box_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self as Box<dyn std::any::Any>
    }
}

#[derive(Debug, Default)]
pub struct ParamListBuilder(LargeListBuilder<ParamBuilder>);

impl ParamListBuilder {
    pub fn append_empty(&mut self) {
        self.0.append(true);
    }

    pub fn as_builder(&mut self) -> &mut LargeListBuilder<ParamBuilder> {
        &mut self.0
    }

    pub fn append_iter<'a, T: 'a>(&mut self, iter: impl IntoIterator<Item = &'a T>) -> bool
    where
        ParamBuilder: StructVisitor<T> + Sized,
    {
        let inner = self.0.values();
        for v in iter {
            inner.append_value(v);
        }
        self.0.append(true);
        true
    }
}

impl core::convert::AsMut<LargeListBuilder<ParamBuilder>> for ParamListBuilder {
    fn as_mut(&mut self) -> &mut LargeListBuilder<ParamBuilder> {
        &mut self.0
    }
}

impl ArrayBuilder for ParamListBuilder {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn finish(&mut self) -> ArrayRef {
        Arc::new(self.0.finish())
    }

    fn finish_cloned(&self) -> ArrayRef {
        Arc::new(self.0.finish_cloned())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self as &dyn std::any::Any
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self as &mut dyn std::any::Any
    }

    fn into_box_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self as Box<dyn std::any::Any>
    }
}

impl<T> StructVisitor<&[T]> for ParamListBuilder
where
    ParamBuilder: StructVisitor<T> + Sized,
{
    fn append_value(&mut self, item: &&[T]) -> bool {
        let inner = self.0.values();
        for v in item.into_iter() {
            inner.append_value(v);
        }
        self.0.append(true);
        true
    }
}

impl VisitorBase for ParamListBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![field!(
            "parameters",
            DataType::LargeList(field!("item", self.0.values_ref().as_struct_type()))
        )]
    }

    fn append_null(&mut self) {
        self.0.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

/// An inner builder for [`mzdata::spectrum::ScanWindow`]
#[derive(Debug, Default)]
pub struct ScanWindowBuilder {
    lower_limit: Float32Builder,
    upper_limit: Float32Builder,
    parameters: ParamListBuilder,
}

impl VisitorBase for ScanWindowBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("scan_window_lower_limit", DataType::Float32),
            field!("scan_window_upper_limit", DataType::Float32),
        ];
        fields.extend(self.parameters.fields());
        fields
    }

    fn append_null(&mut self) {
        self.lower_limit.append_null();
        self.upper_limit.append_null();
        self.parameters.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let fields = self.fields();
        vec![
            MetadataColumn::new(
                "scan window lower limit".into(),
                vec![fields[0].name().to_string()],
                Some(curie!(MS:1000501)),
            )
            .with_unit(Unit::MZ),
            MetadataColumn::new(
                "scan window upper limit".into(),
                vec![fields[1].name().to_string()],
                Some(curie!(MS:1000500)),
            )
            .with_unit(Unit::MZ),
        ]
    }
}

impl StructVisitor<mzdata::spectrum::ScanWindow> for ScanWindowBuilder {
    fn append_value(&mut self, item: &mzdata::spectrum::ScanWindow) -> bool {
        self.lower_limit.append_value(item.lower_bound);
        self.upper_limit.append_value(item.upper_bound);
        self.parameters.append_empty();
        true
    }
}

impl ArrayBuilder for ScanWindowBuilder {
    fn len(&self) -> usize {
        self.lower_limit.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();
        let arrays = vec![
            finish_it!(self.lower_limit),
            finish_it!(self.upper_limit),
            self.parameters.finish(),
        ];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        let arrays = vec![
            Arc::new(self.lower_limit.finish_cloned()),
            Arc::new(self.upper_limit.finish_cloned()),
            self.parameters.finish_cloned(),
        ];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    anyways!();
}

/// A scan's `instrument_configuration_id` that names no configuration: [`ScanBuilder`] writes it as
/// null. DELIBERATE DEVIATION (not upstream): mzdata's `ScanEvent` holds a plain `u32`, and its mzML
/// reader gives a reference to an id the source's list lacks a fresh number, so a dangling source
/// reference would otherwise be stored as a valid-looking integer. The converter sets this value on
/// such a scan (its `mzml_refs`); nothing else produces it — mzdata numbers configurations from 0.
pub const NO_INSTRUMENT_CONFIGURATION: u32 = u32::MAX;

/// A builder for [`mzdata::spectrum::ScanEvent`], mapping to the `scan` table. It carries two indices, the source's index (usually a spectrum),
/// and a unique scan index.
#[derive(Default, Debug)]
pub struct ScanBuilder {
    source_index: UInt64Builder,
    scan_index: UInt64Builder,
    scan_start_time: Float64Builder,
    preset_scan_configuration: UInt32Builder,
    filter_string: LargeStringBuilder,
    ion_injection_time: Float32Builder,
    ion_mobility_value: Float64Builder,
    ion_mobility_type: CURIEBuilder,
    instrument_configuration_id: UInt32Builder,
    spectrum_reference: LargeStringBuilder,
    parameters: ParamListBuilder,
    scan_windows: LargeListBuilder<ScanWindowBuilder>,
    extra: Vec<Box<dyn StructVisitorBuilder<mzdata::spectrum::ScanEvent>>>,
    curies_to_mask: Vec<CURIE>,
    /// VENDORED PATCH (Draft 6, wavelength-spectra.md): a wavelength scan has no ion mobility and
    /// no spectrum reference, so those always-null columns are not written for it.
    wavelength: bool,
}

/// Columns of the MS scan table that the wavelength scan table does not define.
const MS_ONLY_SCAN_COLUMNS: &[&str] = &["ion_mobility_value", "ion_mobility_type", "spectrum_reference"];
/// Their positions in [`ScanBuilder`]'s column list, in descending order for removal.
const MS_ONLY_SCAN_POSITIONS: [usize; 3] = [9, 7, 6];

impl ScanBuilder {
    pub fn for_wavelength_spectra() -> Self {
        Self { wavelength: true, ..Default::default() }
    }

    pub fn extend_extra_fields(
        &mut self,
        iter: impl IntoIterator<Item = Box<dyn StructVisitorBuilder<mzdata::spectrum::ScanEvent>>>,
    ) {
        self.extra.extend(iter);
    }
}

impl VisitorBase for ScanBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("source_index", DataType::UInt64),
            field!("scan_index", DataType::UInt64),
            field!("scan_start_time", DataType::Float64),
            field!("preset_scan_configuration", DataType::UInt32),
            field!("filter_string", DataType::LargeUtf8),
            field!("ion_injection_time", DataType::Float32),
            field!("ion_mobility_value", DataType::Float64),
            field!("ion_mobility_type", self.ion_mobility_type.as_struct_type()),
            field!("instrument_configuration_id", DataType::UInt32),
            field!("spectrum_reference", DataType::LargeUtf8),
        ];
        if self.wavelength {
            fields.retain(|f| !MS_ONLY_SCAN_COLUMNS.contains(&f.name().as_str()));
        }
        fields.extend(self.parameters.fields());
        fields.push(field!(
            "scan_windows",
            DataType::LargeList(field!(
                "item",
                self.scan_windows.values_ref().as_struct_type()
            ))
        ));
        for e in self.extra.iter() {
            fields.extend(e.fields());
        }
        fields
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut columns = Vec::new();
        let fields = self.fields();
        columns.push(metacol!(
            "scan start time",
            [fields[2].name()],
            curie!(MS:1000016),
            Unit::Minute
        ));
        columns.push(metacol!(
            "preset scan configuration",
            [fields[3].name()],
            curie!(MS:1000616)
        ));
        columns.push(metacol!(
            "filter string",
            [fields[4].name()],
            curie!(MS:1000512)
        ));
        columns.push(metacol!(
            "ion injection time",
            [fields[5].name()],
            curie!(MS:1000927),
            Unit::Millisecond
        ));
        for mut f in self.scan_windows.values_ref().map_metadata_columns() {
            f.path.insert(0, "scan_windows".into());
            columns.push(f);
        }
        for e in self.extra.iter() {
            columns.extend(e.map_metadata_columns());
        }
        columns
    }

    fn append_null(&mut self) {
        self.source_index.append_null();
        self.scan_index.append_null();
        self.scan_start_time.append_null();
        self.preset_scan_configuration.append_null();
        self.filter_string.append_null();
        self.ion_injection_time.append_null();
        self.ion_mobility_value.append_null();
        self.ion_mobility_type.append_null();
        self.instrument_configuration_id.append_null();
        self.spectrum_reference.append_null();
        self.parameters.append_null();
        self.scan_windows.append_null();
        for e in self.extra.iter_mut() {
            e.append_null();
        }
    }
}

fn faims_ramp(params: &[Param]) -> Option<&Param> {
    params.iter().find(|p| matches!(p.curie(), Some(curie!(MS:1003450) | curie!(MS:1003451))))
}

const BUILTIN_SCAN_PARAMS: &[CURIE] = &[curie!(MS:1000512), curie!(MS:1000616)];

impl StructVisitor<(u64, u64, &mzdata::spectrum::ScanEvent)> for ScanBuilder {
    fn append_value(&mut self, item: &(u64, u64, &mzdata::spectrum::ScanEvent)) -> bool {
        let (si, sci, item) = item;
        let mut normalized;
        let item = if item.params().iter().any(crate::param::is_legacy_faims_param) {
            normalized = (*item).clone();
            crate::param::normalize_faims_scan(&mut normalized);
            &normalized
        } else {
            *item
        };
        self.source_index.append_value(*si);
        self.scan_index.append_value(*sci);
        self.scan_start_time.append_option(crate::spectrum::stated_scan_time(item));
        self.preset_scan_configuration.append_option(
            item.scan_configuration()
                .map(|i| i.to_u64().unwrap() as u32),
        );
        self.filter_string
            .append_option(item.filter_string().as_deref());
        // Same reasoning as SelectedIon::intensity: 0.0 here is "not reported" for backends that
        // do not record it (timsTOF, imzML), not an injection time of zero milliseconds.
        self.ion_injection_time
            .append_option((item.injection_time != 0.0).then_some(item.injection_time));
        // A NaN mobility means "not measured", and `null` is how that is spelled in a numeric
        // column — writing NaN puts a value in the column that no consumer can use and that
        // silently poisons any min/max or arithmetic over it. Some sources really do carry it:
        // an Agilent 6560 DTIMS mzML in the reference corpus declares
        // `MS:1002476 ion mobility drift time` with `value="nan"` on all 982 scans.
        //
        // Drop the TYPE too when there is no value: declaring a mobility dimension the file cannot
        // populate makes a reader plot an axis with nothing on it.
        let measurement = item.ion_mobility_type().or_else(|| faims_ramp(item.params()));
        let mobility = measurement.and_then(|p| p.to_f64().ok()).filter(|v| !v.is_nan());
        self.ion_mobility_value.append_option(mobility);
        self.ion_mobility_type.append_option(mobility.and(measurement).and_then(|p| p.curie()).as_ref());
        self.instrument_configuration_id.append_option(
            (item.instrument_configuration_id != NO_INSTRUMENT_CONFIGURATION)
                .then_some(item.instrument_configuration_id),
        );
        self.spectrum_reference
            .append_option(item.spectrum_reference.as_ref());

        let val = self.scan_windows.values();
        for window in item.scan_windows.iter() {
            val.append_value(window);
        }
        self.scan_windows.append(true);

        self.curies_to_mask.extend_from_slice(BUILTIN_SCAN_PARAMS);
        for e in self.extra.iter_mut() {
            if e.append_value(item) {
                self.curies_to_mask.extend(e.associated_curie_to_skip());
            }
        }
        self.parameters
            .append_iter(item.params().iter().filter(|p| {
                if mobility.is_some() && measurement == Some(*p) {
                    return false;
                }
                if let Some(c) = p.curie() {
                    !self.curies_to_mask.contains(&c)
                } else {
                    true
                }
            }));
        self.curies_to_mask.clear();
        true
    }
}

impl ArrayBuilder for ScanBuilder {
    fn len(&self) -> usize {
        self.source_index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let schema = self.fields();
        let mut arrays: Vec<ArrayRef> = vec![
            finish_it!(self.source_index),
            finish_it!(self.scan_index),
            finish_it!(self.scan_start_time),
            finish_it!(self.preset_scan_configuration),
            finish_it!(self.filter_string),
            finish_it!(self.ion_injection_time),
            finish_it!(self.ion_mobility_value),
            self.ion_mobility_type.finish(),
            finish_it!(self.instrument_configuration_id),
            finish_it!(self.spectrum_reference),
            self.parameters.finish(),
            finish_it!(self.scan_windows),
        ];
        if self.wavelength {
            for i in MS_ONLY_SCAN_POSITIONS {
                arrays.remove(i);
            }
        }
        finish_extra!(self, arrays);
        Arc::new(StructArray::new(schema.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let schema = self.fields();
        let mut arrays: Vec<ArrayRef> = vec![
            finish_cloned!(self.source_index),
            finish_cloned!(self.scan_index),
            finish_cloned!(self.scan_start_time),
            finish_cloned!(self.preset_scan_configuration),
            finish_cloned!(self.filter_string),
            finish_cloned!(self.ion_injection_time),
            finish_cloned!(self.ion_mobility_value),
            self.ion_mobility_type.finish_cloned(),
            finish_cloned!(self.instrument_configuration_id),
            finish_cloned!(self.spectrum_reference),
            self.parameters.finish_cloned(),
            finish_cloned!(self.scan_windows),
        ];
        if self.wavelength {
            for i in MS_ONLY_SCAN_POSITIONS {
                arrays.remove(i);
            }
        }
        finish_cloned_extra!(self, arrays);
        Arc::new(StructArray::new(schema.into(), arrays, None))
    }

    anyways!();
}

#[derive(Default, Debug)]
pub struct IsolationWindowBuilder {
    target: Float32Builder,
    lower_bound: Float32Builder,
    upper_bound: Float32Builder,
    parameters: ParamListBuilder,
}

impl ArrayBuilder for IsolationWindowBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.target.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let schema = self.fields();
        let arrays: Vec<ArrayRef> = vec![
            finish_it!(self.target),
            finish_it!(self.lower_bound),
            finish_it!(self.upper_bound),
            self.parameters.finish(),
        ];

        Arc::new(StructArray::new(schema.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let schema = self.fields();
        let arrays: Vec<ArrayRef> = vec![
            finish_cloned!(self.target),
            finish_cloned!(self.lower_bound),
            finish_cloned!(self.upper_bound),
            self.parameters.finish_cloned(),
        ];

        Arc::new(StructArray::new(schema.into(), arrays, None))
    }
}

impl IsolationWindowBuilder {
    fn append_with_parameters(
        &mut self,
        item: &mzdata::spectrum::IsolationWindow,
        parameters: &[Param],
    ) {
        match item.flags {
            // `NoIsolation` (mzdata 0.66.7): all ions were fragmented on purpose. Written as nulls,
            // the same arm as `Unknown` and what upstream mzpeak_prototyping `1505fce` does. This is
            // the compile-time placeholder for the mzdata bump: no lane sets the flag yet (all set
            // `Complete`), so the arm is unreachable today. The designed behaviour — keep the
            // acquisition range as target/offsets and append MS:1003159 "no isolation" — is a
            // BACKLOG.md item that changes archive output and the mzML round trip; it is not this.
            mzdata::spectrum::IsolationWindowState::Unknown
            | mzdata::spectrum::IsolationWindowState::NoIsolation => {
                self.lower_bound.append_null();
                self.upper_bound.append_null();
                self.target.append_null();
            }
            mzdata::spectrum::IsolationWindowState::Offset => {
                self.target.append_value(item.target);
                self.lower_bound.append_value(item.lower_bound);
                self.upper_bound.append_value(item.upper_bound);
            }
            mzdata::spectrum::IsolationWindowState::Complete
            | mzdata::spectrum::IsolationWindowState::Explicit => {
                self.target.append_value(item.target);
                // A TARGET-ONLY window (the vendor states the isolation m/z but no width — Waters
                // DDA `Set Mass`, Agilent `MZOfInterest`, an mzML with only MS:1000827) reaches
                // this arm with both bounds still 0.0: mzdata's mzML reader promotes such a window
                // to `Complete`, and the old arithmetic then wrote offsets of ±target, turning
                // "width unknown" into "width = 2·target" (measured on RS080806, Minimal_DDA,
                // En_PPY). Unknown stays unknown: the target is written, the offsets are null.
                let width_unknown = item.lower_bound == 0.0 && item.upper_bound == 0.0 && item.target != 0.0;
                if width_unknown {
                    self.lower_bound.append_null();
                    self.upper_bound.append_null();
                } else {
                    self.lower_bound
                        .append_value(item.target - item.lower_bound);
                    self.upper_bound
                        .append_value(item.upper_bound - item.target);
                }
            }
        }
        self.parameters.append_iter(parameters);
    }
}

impl StructVisitor<mzdata::spectrum::IsolationWindow> for IsolationWindowBuilder {
    fn append_value(&mut self, item: &mzdata::spectrum::IsolationWindow) -> bool {
        self.append_with_parameters(item, &[]);
        true
    }
}

impl VisitorBase for IsolationWindowBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("isolation_window_target", DataType::Float32),
            field!("isolation_window_lower_offset", DataType::Float32),
            field!("isolation_window_upper_offset", DataType::Float32),
        ];
        fields.extend(self.parameters.fields());
        fields
    }

    fn append_null(&mut self) {
        self.target.append_null();
        self.lower_bound.append_null();
        self.upper_bound.append_null();
        self.parameters.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let fields = self.fields();
        vec![
            metacol!(
                "isolation window target m/z",
                [fields[0].name().to_string()],
                curie!(MS:1000827),
                Unit::MZ
            ),
            metacol!(
                "isolation window lower offset",
                [fields[1].name().to_string()],
                curie!(MS:1000828),
                Unit::MZ
            ),
            metacol!(
                "isolation window upper offset",
                [fields[2].name().to_string()],
                curie!(MS:1000829),
                Unit::MZ
            ),
        ]
    }
}

#[derive(Debug)]
pub struct DissociationMethodBuilder(CustomBuilderFromParameterDerived);

impl Default for DissociationMethodBuilder {
    fn default() -> Self {
        Self(
            CustomBuilderFromParameterDerived::from_spec(curie!(MS:1000044), "dissociation method")
                .with_field_name("dissociation_method"),
        )
    }
}

impl ArrayBuilder for DissociationMethodBuilder {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn finish(&mut self) -> ArrayRef {
        self.0.finish()
    }

    fn finish_cloned(&self) -> ArrayRef {
        self.0.finish_cloned()
    }

    anyways!();
}

impl StructVisitor<mzdata::spectrum::Activation> for DissociationMethodBuilder {
    fn append_value(&mut self, item: &mzdata::spectrum::Activation) -> bool {
        if item.methods().is_empty() {
            self.append_null();
            return false;
        }
        // Ensure supplemental methods come after regular methods
        else if item.methods().len() > 1 {
            let mut methods = item.methods().to_vec();
            methods.sort_by_key(|v| {
                matches!(
                    v,
                    DissociationMethodTerm::SupplementalBeamTypeCollisionInducedDissociation
                        | DissociationMethodTerm::SupplementalCollisionInducedDissociation
                )
            });
            let buf: Vec<Param> = methods.into_iter().map(|v| v.to_param().into()).collect();
            return self.0.append_value(&buf);
        } else {
            let buf: Vec<Param> = vec![item.method().unwrap().to_param().into()];
            return self.0.append_value(&buf);
        }
    }

    fn associated_curie_to_skip(&self) -> Option<CURIE> {
        <CustomBuilderFromParameterDerived as StructVisitor<mzdata::spectrum::Activation>>::associated_curie_to_skip(&self.0)
    }
}

impl VisitorBase for DissociationMethodBuilder {
    fn flatten(&self) -> bool {
        <CustomBuilderFromParameterDerived as VisitorBase>::flatten(&self.0)
    }

    fn fields(&self) -> Vec<FieldRef> {
        <CustomBuilderFromParameterDerived as VisitorBase>::fields(&self.0)
    }

    fn append_null(&mut self) {
        <CustomBuilderFromParameterDerived as VisitorBase>::append_null(&mut self.0)
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        <CustomBuilderFromParameterDerived as VisitorBase>::map_metadata_columns(&self.0)
    }
}

#[derive(Default, Debug)]
pub struct ActivationBuilder {
    parameters: ParamListBuilder,
    dissociation_method: DissociationMethodBuilder,
    energy: Float32Builder,
    extra: Vec<Box<dyn StructVisitorBuilder<mzdata::spectrum::Activation>>>,
    curies_to_mask: Vec<CURIE>,
    buffer: Vec<mzdata::Param>,
}

impl ActivationBuilder {
    pub fn supplemental_collision_energy_visitor()
    -> Box<dyn StructVisitorBuilder<mzdata::spectrum::Activation>> {
        Box::new(
            CustomBuilderFromParameter::from_spec(
                curie!(MS:1002680),
                "supplemental collision energy",
                DataType::Float32,
            )
            .with_unit_fixed(Unit::Electronvolt.to_curie()),
        )
    }
}

impl ActivationBuilder {
    /// VENDORED PATCH (mzPeakConverter, Draft 6 `precursor_activation_must`): a spectrum precursor's
    /// activation group MUST hold MS:1000044 `dissociation method` or a child. A group that is there
    /// (a parameter other than the smuggled isolation-window ones, or an energy) but states no method
    /// gets the root term, the broad and honest "some dissociation method", never a specific one or
    /// an energy. A method counts as stated by mzdata's enum, or by a parameter whose accession is the
    /// root or any PSI-MS child of it (so a term newer than the enum is not overruled). An empty group
    /// (an archive's null activation, a source that states none, such as a Thermo TSQ SRM scan whose
    /// filter has no `@cid`) gets the root too: the rule applies to every spectrum precursor's group
    /// (spectra.md, `activation`), and validators judge an all-empty group as missing it. Spectra only:
    /// the rule does not cover chromatogram precursors.
    pub fn classify_unstated_method(
        activation: &mzdata::spectrum::Activation,
    ) -> Option<mzdata::spectrum::Activation> {
        let stated = !activation.methods().is_empty()
            || activation
                .params()
                .iter()
                .any(|p| p.curie().is_some_and(|c| crate::param::is_dissociation_method(&c)));
        (!stated).then(|| {
            let mut a = activation.clone();
            a.methods_mut().push(DissociationMethodTerm::DissociationMethod);
            a
        })
    }
}

impl ArrayBuilder for ActivationBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.parameters.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();
        let mut arrays = vec![
            self.dissociation_method.finish(),
            Arc::new(self.energy.finish()),
            self.parameters.finish(),
        ];

        for e in self.extra.iter_mut() {
            arrays.push(e.finish());
        }
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        let mut arrays = vec![
            self.dissociation_method.finish_cloned(),
            Arc::new(self.energy.finish_cloned()),
            self.parameters.finish_cloned(),
        ];

        for e in self.extra.iter() {
            arrays.push(e.finish_cloned());
        }
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }
}

impl StructVisitor<mzdata::spectrum::Activation> for ActivationBuilder {
    fn append_value(&mut self, item: &mzdata::spectrum::Activation) -> bool {
        self.dissociation_method.append_value(item);
        // Only when the source actually declared one. `Activation::energy` is a plain f32 that
        // DEFAULTS to 0.0, so writing it unconditionally stamped `0.0 eV` onto every MS2 of every
        // file that reports no collision energy — a fabricated measurement indistinguishable from a
        // real one. 0 eV is not a meaningful dissociation energy: absent and zero are treated alike,
        // as they already are for `peak_intensity` and `ion_injection_time`.
        if item.energy != 0.0 {
            self.energy.append_value(item.energy);
        } else {
            self.energy.append_null();
        }
        self.curies_to_mask
            .extend(self.dissociation_method.associated_curie_to_skip());

        self.buffer
            .extend(item.methods().iter().map(|v| Param::from(v.to_param())));
        for e in self.extra.iter_mut() {
            if e.append_value(item) {
                self.curies_to_mask.extend(e.associated_curie_to_skip());
            }
        }

        self.parameters
            .append_iter(item.params().iter().chain(self.buffer.iter()).filter(|p| {
                if crate::param::restore_precursor_window_param(p).is_some() {
                    false
                } else if let Some(c) = p.curie() {
                    !self.curies_to_mask.contains(&c)
                } else {
                    true
                }
            }));
        self.curies_to_mask.clear();
        self.buffer.clear();
        true
    }
}

impl VisitorBase for ActivationBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = self.dissociation_method.fields();
        fields.push(Arc::new(Field::new(
            "collision_energy",
            DataType::Float32,
            true,
        )));
        fields.extend(self.parameters.fields());
        for e in self.extra.iter() {
            fields.extend(e.fields());
        }
        fields
    }

    fn append_null(&mut self) {
        self.parameters.append_null();
        self.dissociation_method.append_null();
        self.energy.append_null();
        self.extra.iter_mut().for_each(|e| e.append_null());
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols: Vec<MetadataColumn> = self
            .extra
            .iter()
            .map(|e| e.map_metadata_columns())
            .flatten()
            .collect();
        cols.extend(self.dissociation_method.map_metadata_columns());
        cols.push(metacol!(
            "collision energy",
            ["collision_energy"],
            mzdata::curie!(MS:1000045),
            Unit::Electronvolt
        ));
        cols
    }
}

#[derive(Default, Debug)]
pub struct PrecursorBuilder {
    source_index: UInt64Builder,
    precursor_index: UInt64Builder,
    precursor_id: LargeStringBuilder,
    isolation_window: IsolationWindowBuilder,
    activation: ActivationBuilder,
    /// VENDORED PATCH (Draft 6 spectra.md:287-289): the `ms_level` column of the precursor
    /// spectrum, spectrum precursors only (chromatograms.md defines no such column).
    ms_level: Option<UInt8Builder>,
}

impl PrecursorBuilder {
    /// The builder of `spectra_metadata_precursors`, with its `ms_level` column.
    pub fn for_spectra() -> Self {
        Self { ms_level: Some(UInt8Builder::default()), ..Default::default() }
    }

    /// Append a row whose precursor spectrum is at `ms_level` (written only by a spectrum builder).
    pub fn append_with_ms_level(
        &mut self,
        item: &(u64, Option<u64>, &mzdata::spectrum::Precursor),
        ms_level: Option<u8>,
    ) -> bool {
        if let Some(b) = self.ms_level.as_mut() {
            b.append_option(ms_level);
        }
        self.append_row(item)
    }

    pub fn extend_extra_activation_fields(
        &mut self,
        iter: impl IntoIterator<Item = Box<dyn StructVisitorBuilder<mzdata::spectrum::Activation>>>,
    ) {
        self.activation.extra.extend(iter);
    }
}

impl ArrayBuilder for PrecursorBuilder {
    fn len(&self) -> usize {
        self.source_index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();

        let arrays = vec![
            finish_it!(self.source_index),
            finish_it!(self.precursor_index),
            finish_it!(self.precursor_id),
            self.isolation_window.finish(),
            self.activation.finish(),
        ];
        let mut arrays = arrays;
        if let Some(b) = self.ms_level.as_mut() {
            arrays.push(finish_it!(b));
        }

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();

        let arrays = vec![
            finish_cloned!(self.source_index),
            finish_cloned!(self.precursor_index),
            finish_cloned!(self.precursor_id),
            self.isolation_window.finish_cloned(),
            self.activation.finish_cloned(),
        ];
        let mut arrays = arrays;
        if let Some(b) = self.ms_level.as_ref() {
            arrays.push(finish_cloned!(b));
        }

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    anyways!();
}

/// The native scan bounds define the window. Selected-ion mobility is a different quantity and
/// can even lie outside it. Use the midpoint in calibrated 1/K0 solely as the interval reference.
fn mobility_window_parameters(ions: &[mzdata::spectrum::SelectedIon]) -> Option<[Param; 4]> {
    let mut observed = None;
    for ion in ions {
        let mut lower = None;
        let mut upper = None;
        for param in ion.params.as_deref().map(Vec::as_slice).unwrap_or_default() {
            let bound = match param.curie() {
                Some(MZP_IM_WINDOW_LOWER) => &mut lower,
                Some(MZP_IM_WINDOW_UPPER) => &mut upper,
                _ => continue,
            };
            let value = param.value.to_f64().ok()?;
            if param.unit != Unit::VoltSecondPerSquareCentimeter
                || !value.is_finite()
                || bound.is_some_and(|previous| previous != value)
            {
                return None;
            }
            *bound = Some(value);
        }
        match (lower, upper) {
            (None, None) => {}
            (Some(lo), Some(hi)) if lo <= hi && observed.is_none_or(|prior| prior == (lo, hi)) => {
                observed = Some((lo, hi));
            }
            _ => return None,
        }
    }
    let (lo, hi) = observed?;
    let target = lo.midpoint(hi);
    let mobility = |name, term, value| {
        Param::builder()
            .name(name)
            .curie(term)
            .value(value)
            .unit(Unit::VoltSecondPerSquareCentimeter)
            .build()
    };
    Some([
        mobility("ion mobility isolation window target", curie!(MS:1004014), target),
        mobility(
            "ion mobility isolation window lower offset",
            curie!(MS:1004015),
            target - lo,
        ),
        mobility(
            "ion mobility isolation window upper offset",
            curie!(MS:1004016),
            hi - target,
        ),
        Param::builder()
            .name(crate::param::MOBILITY_WINDOW_DERIVATION)
            .value("arithmetic midpoint of the calibrated inverse reduced ion mobility bounds")
            .build(),
    ])
}

impl StructVisitor<(u64, Option<u64>, &mzdata::spectrum::Precursor)> for PrecursorBuilder {
    fn append_value(&mut self, item: &(u64, Option<u64>, &mzdata::spectrum::Precursor)) -> bool {
        self.append_with_ms_level(item, None)
    }
}

impl PrecursorBuilder {
    fn append_row(&mut self, item: &(u64, Option<u64>, &mzdata::spectrum::Precursor)) -> bool {
        let (i, j, item) = item;
        self.source_index.append_value(*i);
        self.precursor_index.append_option(*j);
        self.precursor_id.append_option(item.precursor_id.as_ref());
        let stated: Vec<_> = item.activation.params().iter()
            .filter_map(crate::param::restore_precursor_window_param)
            .collect();
        if !stated.is_empty() {
            self.isolation_window.append_with_parameters(&item.isolation_window, &stated);
        } else if let Some(parameters) = mobility_window_parameters(&item.ions) {
            self.isolation_window.append_with_parameters(&item.isolation_window, &parameters);
        } else {
            self.isolation_window.append_value(&item.isolation_window);
        }
        self.activation.append_value(&item.activation);
        true
    }
}

impl VisitorBase for PrecursorBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!("source_index", DataType::UInt64),
            field!("precursor_index", DataType::UInt64),
            field!("precursor_id", DataType::LargeUtf8),
            field!("isolation_window", self.isolation_window.as_struct_type()),
            field!("activation", self.activation.as_struct_type()),
        ]
        .into_iter()
        .chain(self.ms_level.is_some().then(|| field!("ms_level", DataType::UInt8)))
        .collect()
    }

    fn append_null(&mut self) {
        self.source_index.append_null();
        self.precursor_index.append_null();
        self.precursor_id.append_null();
        self.isolation_window.append_null();
        self.activation.append_null();
        if let Some(b) = self.ms_level.as_mut() {
            b.append_null();
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols = Vec::new();
        for mut col in self.isolation_window.map_metadata_columns() {
            col.path.insert(0, "isolation_window".into());
            cols.push(col);
        }
        for mut col in self.activation.map_metadata_columns() {
            col.path.insert(0, "activation".into());
            cols.push(col);
        }
        if self.ms_level.is_some() {
            cols.push(metacol!("ms level", ["ms_level"], curie!(MS:1000511)));
        }
        cols
    }
}

#[derive(Default, Debug)]
pub struct SelectedIonBuilder {
    source_index: UInt64Builder,
    precursor_ordinals: bool,
    has_precursor_ordinals: bool,
    next_ion_index: u64,
    ion_index: UInt64Builder,
    precursor_ordinal: UInt32Builder,
    precursor_index: UInt64Builder,
    selected_ion_mz: Float64Builder,
    charge_state: Int32Builder,
    intensity: Float32Builder,
    ion_mobility: Float64Builder,
    ion_mobility_type: CURIEBuilder,
    parameters: ParamListBuilder,
    extra: Vec<Box<dyn StructVisitorBuilder<mzdata::spectrum::SelectedIon>>>,
    curies_to_mask: Vec<CURIE>,
}

impl SelectedIonBuilder {
    fn for_spectra() -> Self {
        Self { precursor_ordinals: true, ..Self::default() }
    }

    /// The ZIP writer sees the complete selected-ion table before choosing its schema.
    pub(super) fn omit_unused_precursor_ordinal(&mut self) {
        if !self.has_precursor_ordinals {
            self.precursor_ordinals = false;
            self.precursor_ordinal = UInt32Builder::new();
        }
    }

    pub fn extend_extra_fields(
        &mut self,
        iter: impl IntoIterator<Item = Box<dyn StructVisitorBuilder<mzdata::spectrum::SelectedIon>>>,
    ) {
        self.extra.extend(iter);
    }
}

impl ArrayBuilder for SelectedIonBuilder {
    fn len(&self) -> usize {
        self.source_index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();

        let mut arrays = vec![
            finish_it!(self.source_index),
            finish_it!(self.precursor_index),
            finish_it!(self.selected_ion_mz),
            finish_it!(self.charge_state),
            finish_it!(self.intensity),
            finish_it!(self.ion_mobility),
            self.ion_mobility_type.finish(),
            self.parameters.finish(),
        ];

        arrays.push(Arc::new(self.ion_index.finish()));
        if self.precursor_ordinals {
            arrays.push(Arc::new(self.precursor_ordinal.finish()));
        }
        finish_extra!(self, arrays);

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();

        let mut arrays = vec![
            finish_cloned!(self.source_index),
            finish_cloned!(self.precursor_index),
            finish_cloned!(self.selected_ion_mz),
            finish_cloned!(self.charge_state),
            finish_cloned!(self.intensity),
            finish_cloned!(self.ion_mobility),
            self.ion_mobility_type.finish_cloned(),
            self.parameters.finish_cloned(),
        ];

        arrays.push(Arc::new(self.ion_index.finish_cloned()));
        if self.precursor_ordinals {
            arrays.push(Arc::new(self.precursor_ordinal.finish_cloned()));
        }
        finish_cloned_extra!(self, arrays);

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    anyways!();
}

impl StructVisitor<(u64, Option<u64>, &mzdata::spectrum::SelectedIon)> for SelectedIonBuilder {
    fn append_value(&mut self, (source, parent, ion): &(u64, Option<u64>, &mzdata::spectrum::SelectedIon)) -> bool {
        self.append_value(&(*source, *parent, None, *ion))
    }
}

impl StructVisitor<(u64, Option<u64>, Option<u32>, &mzdata::spectrum::SelectedIon)> for SelectedIonBuilder {
    fn append_value(&mut self, item: &(u64, Option<u64>, Option<u32>, &mzdata::spectrum::SelectedIon)) -> bool {
        let (i, j, ordinal, item) = item;
        self.ion_index.append_value(self.next_ion_index);
        self.next_ion_index += 1;
        if self.precursor_ordinals {
            self.has_precursor_ordinals |= ordinal.is_some();
            self.precursor_ordinal.append_option(*ordinal);
        }
        self.source_index.append_value(*i);
        self.precursor_index.append_option(*j);
        // `null` means "absent"; 0.0 would assert an ion measured at m/z 0, which is not a
        // possible measurement. mzdata's SelectedIon.mz is a plain f64, so a source that omits
        // MS:1000744 -- Bruker diaTracer mzML routinely does, carrying only charge and intensity
        // -- arrives here as 0.0 and is indistinguishable from a reported value. Written as 0.0 it
        // silently ruins every consumer that prefers a PRESENT ion m/z over the isolation-window
        // target: measured on a 3,086,644-spectrum diaPASEF run, FASTag tagged against precursor
        // m/z 0 and returned 0 tags where the same run as mzML gives 62 million, with exit 0.
        // Same reasoning as `intensity` below and `ion_injection_time` above.
        self.selected_ion_mz
            .append_option((item.mz.is_finite() && item.mz > 0.0).then_some(item.mz));
        self.charge_state.append_option(item.charge());
        // mzdata uses +0.0 for vendor lanes that have no measured intensity.
        // mzML import and archive decoding use -0.0 to distinguish an explicit
        // numeric zero from that default; write a regular numeric zero on disk.
        let intensity = item.intensity;
        self.intensity.append_option(
            (intensity.is_finite() && intensity.to_bits() != 0.0_f32.to_bits())
                .then_some(if intensity == 0.0 { 0.0 } else { intensity }),
        );

        if let Some(im_val) = item.ion_mobility_type().or_else(|| faims_ramp(item.params())) {
            self.ion_mobility.append_value(im_val.to_f64().unwrap());
            let c = im_val.curie();
            self.ion_mobility_type.append_option(c.as_ref());
            self.curies_to_mask.extend(c);
        } else {
            self.ion_mobility.append_null();
            self.ion_mobility_type.append_null();
        };

        for e in self.extra.iter_mut() {
            if e.append_value(item) {
                self.curies_to_mask.extend(e.associated_curie_to_skip());
            }
        }
        self.parameters
            .append_iter(item.params().iter().filter(|p| {
                if let Some(c) = p.curie() {
                    !self.curies_to_mask.contains(&c)
                } else {
                    true
                }
            }));
        self.curies_to_mask.clear();
        true
    }
}

impl VisitorBase for SelectedIonBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("source_index", DataType::UInt64),
            field!("precursor_index", DataType::UInt64),
            field!("selected_ion_mz", DataType::Float64),
            field!("charge_state", DataType::Int32),
            field!("peak_intensity", DataType::Float32),
            field!("ion_mobility_value", DataType::Float64),
            field!("ion_mobility_type", self.ion_mobility_type.as_struct_type()),
        ];
        fields.extend(self.parameters.fields());
        fields.push(field!("selected_ion_index", DataType::UInt64));
        if self.precursor_ordinals {
            fields.push(field!(crate::param::PRECURSOR_ORDINAL_COLUMN, DataType::UInt32));
        }
        for e in self.extra.iter() {
            fields.extend(e.fields());
        }
        fields
    }

    fn append_null(&mut self) {
        self.source_index.append_null();
        self.ion_index.append_null();
        if self.precursor_ordinals {
            self.precursor_ordinal.append_null();
        }
        self.precursor_index.append_null();
        self.selected_ion_mz.append_null();
        self.charge_state.append_null();
        self.intensity.append_null();
        self.ion_mobility.append_null();
        self.ion_mobility_type.append_null();
        self.parameters.append_null();
        for e in self.extra.iter_mut() {
            e.append_null();
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols = Vec::new();
        let fields = self.fields();
        cols.extend([
            metacol!(
                "selected ion m/z",
                [fields[2].name()],
                curie!(MS:1000744),
                Unit::MZ
            ),
            metacol!("charge state", [fields[3].name()], curie!(MS:1000041)),
            metacol!(
                "peak intensity",
                [fields[4].name()],
                curie!(MS:1000042),
                Unit::DetectorCounts
            ),
        ]);
        if self.precursor_ordinals {
            cols.push(MetadataColumn::new(
                crate::param::PRECURSOR_ORDINAL_NAME.to_owned(),
                vec![crate::param::PRECURSOR_ORDINAL_COLUMN.to_owned()],
                None,
            ));
        }
        for e in self.extra.iter() {
            cols.extend(e.map_metadata_columns());
        }
        cols
    }
}

#[derive(Debug)]
pub struct AuxiliaryArrayBuilder {
    data: LargeListBuilder<UInt8Builder>,
    name: ParamBuilder,
    data_type: CURIEBuilder,
    compression: CURIEBuilder,
    items: Int64Builder,
    unit: CURIEBuilder,
    parameters: ParamListBuilder,
    data_processing_ref: LargeStringBuilder,
}

impl Default for AuxiliaryArrayBuilder {
    fn default() -> Self {
        Self {
            data: LargeListBuilder::new(UInt8Builder::new()).with_field(field!(
                "item",
                DataType::UInt8,
                false
            )),
            name: Default::default(),
            data_type: Default::default(),
            compression: Default::default(),
            items: Default::default(),
            unit: Default::default(),
            parameters: Default::default(),
            data_processing_ref: Default::default(),
        }
    }
}

impl VisitorBase for AuxiliaryArrayBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!(
                "data",
                DataType::LargeList(field!("item", DataType::UInt8, false)),
                false
            ),
            field!("name", self.name.as_struct_type(), false),
            field!("data_type", self.data_type.as_struct_type(), false),
            field!("compression", self.compression.as_struct_type(), false),
            field!("items", DataType::Int64, false),
            field!("unit", self.unit.as_struct_type()),
            field!(
                "parameters",
                DataType::LargeList(field!(
                    "item",
                    self.parameters.0.values_ref().as_struct_type()
                ))
            ),
            field!("data_processing_id", DataType::LargeUtf8),
        ]
    }

    fn append_null(&mut self) {
        self.data.append(true);
        self.name.append_value(&ArrayType::nonstandard("").as_param(None));
        self.data_type.0.append_value("MS:1000518");
        self.compression.0.append_value("MS:1000576");
        self.items.append_value(0);
        self.unit.append_null();
        self.parameters.append_null();
        self.data_processing_ref.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl StructVisitor<AuxiliaryArray> for AuxiliaryArrayBuilder {
    fn append_value(&mut self, item: &AuxiliaryArray) -> bool {
        self.data.values().append_slice(&item.data);
        self.data.append(true);
        self.name.append_value(&item.name);
        self.data_type.append_value(&item.data_type);
        self.compression.append_value(&item.compression);
        self.items.append_value(item.items);
        self.unit.append_option(item.unit.as_ref());
        self.parameters.append_value(&item.parameters.as_slice());
        self.data_processing_ref
            .append_option(item.data_processing_ref.as_ref());
        true
    }
}

impl ArrayBuilder for AuxiliaryArrayBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.name.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();

        let arrays: Vec<ArrayRef> = vec![
            finish_it!(self.data),
            self.name.finish(),
            self.data_type.finish(),
            self.compression.finish(),
            finish_it!(self.items),
            self.unit.finish(),
            finish_it!(self.parameters),
            finish_it!(self.data_processing_ref),
        ];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();

        let arrays: Vec<ArrayRef> = vec![
            finish_cloned!(self.data),
            self.name.finish_cloned(),
            self.data_type.finish_cloned(),
            self.compression.finish_cloned(),
            finish_cloned!(self.items),
            self.unit.finish_cloned(),
            finish_cloned!(self.parameters),
            finish_cloned!(self.data_processing_ref),
        ];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }
}

#[derive(Debug)]
pub enum SpectrumVisitor {
    Description(Box<dyn StructVisitorBuilder<SpectrumDescription>>),
}

impl ArrayBuilder for SpectrumVisitor {
    anyways!();

    fn len(&self) -> usize {
        match self {
            Self::Description(builder) => builder.len(),
        }
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Description(builder) => builder.finish(),
        }
    }

    fn finish_cloned(&self) -> ArrayRef {
        match self {
            Self::Description(builder) => builder.finish_cloned(),
        }
    }
}

impl StructVisitor<SpectrumDescription> for SpectrumVisitor {
    fn append_value(&mut self, item: &SpectrumDescription) -> bool {
        match self {
            Self::Description(builder) => builder.append_value(item),
        }
    }
}

impl VisitorBase for SpectrumVisitor {
    fn flatten(&self) -> bool {
        match self {
            SpectrumVisitor::Description(struct_visitor_builder) => {
                struct_visitor_builder.flatten()
            }
        }
    }

    fn fields(&self) -> Vec<FieldRef> {
        match self {
            SpectrumVisitor::Description(struct_visitor_builder) => struct_visitor_builder.fields(),
        }
    }

    fn append_null(&mut self) {
        match self {
            SpectrumVisitor::Description(struct_visitor_builder) => {
                struct_visitor_builder.append_null()
            }
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        match self {
            Self::Description(builder) => builder.map_metadata_columns(),
        }
    }
}

const SPACING_MODEL_COLUMN: &str = "polynomial_delta_coordinate_interpolation_parameters";

#[derive(Default, Debug)]
pub struct SpectrumDetailsBuilder {
    index: UInt64Builder,
    id: LargeStringBuilder,
    ms_level: UInt8Builder,
    time: Float64Builder,
    polarity: Int8Builder,
    spectrum_representation: CURIEBuilder,
    spectrum_type: CURIEBuilder,
    lowest_observed_mz: Float64Builder,
    highest_observed_mz: Float64Builder,
    number_of_data_points: UInt64Builder,
    number_of_peaks: UInt64Builder,
    base_peak_mz: Float64Builder,
    base_peak_intensity: Float32Builder,
    total_ion_current: Float32Builder,
    data_processing_id: LargeStringBuilder,
    parameters: ParamListBuilder,
    auxiliary_arrays: LargeListBuilder<AuxiliaryArrayBuilder>,
    number_of_auxiliary_arrays: UInt32Builder,
    mz_delta_model: LargeListBuilder<Float64Builder>,
    extra: Vec<SpectrumVisitor>,

    curies_to_mask: Vec<mzdata::params::CURIE>,
}

impl SpectrumDetailsBuilder {
    pub fn extend_extra_fields(&mut self, iter: impl IntoIterator<Item = SpectrumVisitor>) {
        self.extra.extend(iter);
    }
}

impl VisitorBase for SpectrumDetailsBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("index", DataType::UInt64),
            field!("id", DataType::LargeUtf8),
            field!("ms_level", DataType::UInt8),
            field!("time", DataType::Float64),
            field!("scan_polarity", DataType::Int8),
            field!(
                "spectrum_representation",
                self.spectrum_representation.as_struct_type()
            ),
            field!("spectrum_type", self.spectrum_type.as_struct_type()),
            field!("lowest_observed_mz", DataType::Float64),
            field!("highest_observed_mz", DataType::Float64),
            field!("number_of_data_points", DataType::UInt64),
            field!("number_of_peaks", DataType::UInt64),
            field!("base_peak_mz", DataType::Float64),
            field!("base_peak_intensity", DataType::Float32),
            field!("total_ion_current", DataType::Float32),
            field!("data_processing_id", DataType::LargeUtf8),
            field!(
                "parameters",
                DataType::LargeList(field!(
                    "item",
                    self.parameters.0.values_ref().as_struct_type()
                ))
            ),
            field!(
                "auxiliary_arrays",
                DataType::LargeList(field!(
                    "item",
                    self.auxiliary_arrays.values_ref().as_struct_type()
                ))
            ),
            field!("number_of_auxiliary_arrays", DataType::UInt32),
            field!(
                SPACING_MODEL_COLUMN,
                DataType::LargeList(field!("item", DataType::Float64))
            ),
        ];

        for e in self.extra.iter() {
            fields.extend(e.fields());
        }
        fields
    }

    fn append_null(&mut self) {
        self.index.append_null();
        self.id.append_null();
        self.ms_level.append_null();
        self.time.append_null();
        self.polarity.append_null();
        self.spectrum_representation.append_null();
        self.spectrum_type.append_null();
        self.lowest_observed_mz.append_null();
        self.highest_observed_mz.append_null();
        self.number_of_data_points.append_null();
        self.number_of_peaks.append_null();
        self.base_peak_mz.append_null();
        self.base_peak_intensity.append_null();
        self.total_ion_current.append_null();
        self.data_processing_id.append_null();
        self.parameters.append_null();
        self.auxiliary_arrays.append_null();
        self.number_of_auxiliary_arrays.append_null();
        self.mz_delta_model.append_null();
        for e in self.extra.iter_mut() {
            e.append_null();
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols = Vec::new();
        let fields = self.fields();
        cols.extend([
            metacol!("ms level", [fields[2].name()], curie!(MS:1000511)),
            // `time` was previously unmapped, so its unit — which spectra.md makes a MUST — was not
            // discoverable from the index at all.
            metacol!("scan start time", [fields[3].name()], curie!(MS:1000016), Unit::Minute),
            metacol!("scan polarity", [fields[4].name()], curie!(MS:1000465)),
            metacol!(
                "spectrum representation",
                [fields[5].name()],
                curie!(MS:1000525)
            )
            .with_term_marker(true),
            metacol!("spectrum type", [fields[6].name()], curie!(MS:1000559))
                .with_term_marker(true),
            metacol!(
                "lowest observed m/z",
                [fields[7].name()],
                curie!(MS:1000528),
                Unit::MZ
            ),
            metacol!(
                "highest observed m/z",
                [fields[8].name()],
                curie!(MS:1000527),
                Unit::MZ
            ),
            metacol!(
                "number of data points",
                [fields[9].name()],
                curie!(MS:1003060)
            ),
            metacol!("number of peaks", [fields[10].name()], curie!(MS:1003059)),
            metacol!(
                "base peak m/z",
                [fields[11].name()],
                curie!(MS:1000504),
                Unit::MZ
            ),
            metacol!(
                "base peak intensity",
                [fields[12].name()],
                curie!(MS:1000505),
                Unit::DetectorCounts
            ),
            metacol!(
                "total ion current",
                [fields[13].name()],
                curie!(MS:1000285),
                Unit::DetectorCounts
            ),
            metacol!("polynomial delta coordinate interpolation parameters", [SPACING_MODEL_COLUMN], curie!(MS:1003821)),
        ]);
        for e in self.extra.iter() {
            cols.extend(e.map_metadata_columns());
        }
        cols
    }
}

const BUILTIN_SPECTRUM_PARAMS: &[CURIE] = &[
    curie!(MS:1000504),
    curie!(MS:1000505),
    curie!(MS:1000285),
    curie!(MS:1000527),
    curie!(MS:1000528),
    curie!(MS:1000579),
    curie!(MS:1000580),
];

impl SpectrumDetailsBuilder {
    fn raw_summaries<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &self,
        item: &S,
    ) -> mzdata::spectrum::SpectrumSummary {
        let summaries = item
            .raw_arrays()
            .map(|v| RefPeakDataLevel::<C, D>::RawData(v).fetch_summaries())
            .unwrap_or_else(|| item.peaks().fetch_summaries());
        summaries
    }

    fn peak_summaries<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &self,
        item: &S,
    ) -> Option<mzdata::spectrum::SpectrumSummary> {
        let peaks = item.peaks();
        match &peaks {
            RefPeakDataLevel::Missing | RefPeakDataLevel::RawData(_) => None,
            RefPeakDataLevel::Centroid(_) | RefPeakDataLevel::Deconvoluted(_) => {
                Some(peaks.fetch_summaries())
            }
        }
    }

    pub fn append_value<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &mut self,
        index: u64,
        item: &S,
        entry_derived: EntryMetadataDerivedFromData,
    ) -> bool {
        self.curies_to_mask.clear();

        let summaries = self.raw_summaries(item);
        let pk_summaries = self.peak_summaries(item);

        let n_pts = entry_derived
            .data_point_count
            .unwrap_or_else(|| summaries.len()) as u64;
        let n_pks = entry_derived
            .peak_count
            .or(pk_summaries.as_ref().map(|p| p.len()));
        let base_peak_mz = if n_pts > 0 {
            Some(summaries.base_peak.mz)
        } else {
            pk_summaries.as_ref().map(|s| s.base_peak.mz)
        };
        let base_peak_intensity = if n_pts > 0 {
            Some(summaries.base_peak.intensity)
        } else {
            pk_summaries.as_ref().map(|s| s.base_peak.intensity)
        };

        // DEFENCE IN DEPTH for grid / ims-compact lanes (see also the observed-m/z-range fallback
        // below). A spectrum whose raw arrays carry an INTEGER axis (`tof`, `tof_index`) instead of
        // `m/z array` yields NO data-derived summary at all: mzdata's `fetch_summaries` bails when
        // `mzs()` errors, so tic folds to 0.0, base peak to (0.0, 0.0) and count to 0. That shipped
        // `total_ion_current = 0` on every gridded spectrum of several published archives while the
        // peak data itself was intact. When the derived summary is empty, read the explicit
        // MS:1000285 / MS:1000504 / MS:1000505 the writer's caller set on the description from the
        // pre-grid m/z. These CURIEs are in BUILTIN_SPECTRUM_PARAMS (masked out of the generic
        // params blob) but `get_param_by_curie` still sees them on the item.
        //
        // The gate names the CAUSE, not the symptom: raw arrays that carry SIGNAL on a non-m/z
        // axis. Two things depend on that precision.
        //
        //  * It must fire even when a peak list is attached. A dual `.lcd` scan (profile + centroid)
        //    keeps its centroid `PeakSet` through the grid route, so a gate of "no derived summary
        //    anywhere" would be false and the two published Shimadzu archives would keep shipping
        //    `total_ion_current = 0` — the very rows this fallback exists for.
        //  * It must NOT fire for a genuinely empty spectrum. An mzML `defaultArrayLength="0"` scan
        //    still carries MS:1000285/504/505 in its header; reading them would stamp a measurement
        //    onto a row with zero data points and zero peaks. Its arrays hold an EMPTY intensity
        //    array (and usually an empty `m/z array`), so `mz_less_signal` is false and it keeps
        //    tic = 0 with a null base peak.
        //
        // A spectrum whose arrays DO carry m/z is never touched, even when its derived summary is a
        // legitimate zero.
        let mz_less_signal = item.raw_arrays().is_some_and(|a| {
            a.mzs().is_err() && a.intensities().is_ok_and(|i| !i.is_empty())
        });
        let derived_empty = summaries.len() == 0 && mz_less_signal;
        let finite_pos = |v: f64| v.is_finite() && v > 0.0;
        let param_f64 = |c: CURIE| {
            item.get_param_by_curie(&c)
                .and_then(|p| p.to_f64().ok())
                .filter(|v| finite_pos(*v))
        };
        let (base_peak_mz, base_peak_intensity, tic) = if derived_empty {
            // Both halves of the base peak or neither: half a base peak is not a measurement.
            let (bp_mz, bp_int) = match (param_f64(curie!(MS:1000504)), param_f64(curie!(MS:1000505)))
            {
                (Some(mz), Some(int)) => (Some(mz), Some(int as f32)),
                _ => (base_peak_mz, base_peak_intensity),
            };
            let tic = param_f64(curie!(MS:1000285))
                .map(|v| v as f32)
                .unwrap_or(summaries.tic);
            (bp_mz, bp_int, tic)
        } else {
            (base_peak_mz, base_peak_intensity, summaries.tic)
        };

        let spectrum_type = if let Some(v) = item
            .spectrum_type()
            .map(|t| crate::CURIE::from(t.to_param().curie().unwrap()))
        {
            v
        } else {
            match item.ms_level() {
                0 => {
                    log::warn!(
                        "Couldn't infer spectrum type from MS level, no explicit type specified. Defaulting to MS1 spectrum (MS:1000579)"
                    );
                    curie!(MS:1000579)
                }
                1 => curie!(MS:1000579),
                _ => curie!(MS:1000580),
            }
        };

        self.index.append_value(index);
        self.id.append_value(item.id());
        self.ms_level.append_value(item.ms_level());
        // The earliest time the scans state, null when none does (`stated_start_time`).
        self.time.append_option(crate::spectrum::stated_start_time(item.acquisition()));
        self.polarity.append_option(match item.polarity() {
            ScanPolarity::Positive => Some(1),
            ScanPolarity::Negative => Some(-1),
            ScanPolarity::Unknown => None,
        });
        self.spectrum_representation
            .append_option(match item.signal_continuity() {
                // `spectrum representation` (a child of MS:1000525) is MUST-level for every
                // spectrum -- `schema/table_rules.json` `spectrum_must`, requirement_level MUST.
                // Emitting null made every Unknown-continuity spectrum non-conformant. We already
                // assume profile for Unknown everywhere else (the warn below, and the counts), so
                // say so rather than leaving a required term absent.
                mzdata::spectrum::SignalContinuity::Unknown => Some(&curie!(MS:1000128)),
                mzdata::spectrum::SignalContinuity::Centroid => Some(&curie!(MS:1000127)),
                mzdata::spectrum::SignalContinuity::Profile => Some(&curie!(MS:1000128)),
            });

        self.spectrum_type.append_value(&spectrum_type);

        // Observed-m/z range. Normally derived from the m/z data array, but grid / ims-compact
        // spectra REPLACE the m/z array with an integer tof/tof_index axis, so the data-derived
        // range collapses to (0,0). In that case, fall back to the explicit MS:1000528 / MS:1000527
        // params the converter set on the description from the reconstructed m/z (B.3). An EMPTY
        // spectrum (no peaks — e.g. newer-timsTOF blank frames) has NEITHER, so write NULL rather
        // than 0.0: a literal observed m/z of 0 would drag the file-level lowest-observed-m/z to 0
        // and mislabel a non-observation as a measurement.
        // `> 0.0` alone is NOT enough: a min over an EMPTY peak list folds to `f64::INFINITY`, and
        // `inf > 0.0` is true, so the +inf sailed through the very check this comment describes.
        // 546 empty centroid spectra across 4 reference archives were written with
        // `lowest_observed_mz = +inf` while `highest_observed_mz` on the same rows was null — the two
        // bounds disagreeing about how to say "absent", and poisoning any reader that computes a
        // file-level m/z range by aggregation. Require a FINITE positive value on both sides.
        let (data_lo, data_hi) = summaries.mz_range;
        let lo_mz = if finite_pos(data_lo) {
            Some(data_lo)
        } else {
            item.get_param_by_curie(&curie!(MS:1000528))
                .and_then(|p| p.to_f64().ok())
                .filter(|v| finite_pos(*v))
        };
        let hi_mz = if finite_pos(data_hi) {
            Some(data_hi)
        } else {
            item.get_param_by_curie(&curie!(MS:1000527))
                .and_then(|p| p.to_f64().ok())
                .filter(|v| finite_pos(*v))
        };
        self.lowest_observed_mz.append_option(lo_mz);
        self.highest_observed_mz.append_option(hi_mz);

        self.base_peak_mz.append_option(base_peak_mz);
        self.base_peak_intensity.append_option(base_peak_intensity);
        self.total_ion_current.append_value(tic);
        match item.signal_continuity() {
            SignalContinuity::Unknown => {
                log::warn!(
                    "Signal continuity was unknown for {index} = {}, assuming profile",
                    item.id()
                );
                self.number_of_data_points.append_value(n_pts as u64);
                self.number_of_peaks.append_null();
            }
            SignalContinuity::Centroid => {
                let n = if n_pts == 0 {
                    n_pks.unwrap_or_default() as u64
                } else {
                    n_pts as u64
                };
                self.number_of_peaks.append_value(n);
                self.number_of_data_points.append_null();
            }
            SignalContinuity::Profile => {
                let pk_pts = pk_summaries.as_ref().map(|v| v.len() as u64);
                self.number_of_peaks.append_option(pk_pts);
                self.number_of_data_points.append_value(n_pts as u64);
            }
        }

        append_processing_reference(&mut self.data_processing_id, item.params());

        if let Some(arrays) = entry_derived.auxiliary_arrays.as_ref() {
            let b = self.auxiliary_arrays.values();
            for a in arrays {
                b.append_value(a);
            }
            self.auxiliary_arrays.append(true);
        } else {
            self.auxiliary_arrays.append_null();
        }

        self.number_of_auxiliary_arrays.append_value(
            entry_derived
                .auxiliary_arrays
                .map(|v| v.len())
                .unwrap_or_default() as u32,
        );

        match entry_derived.mz_delta_model {
            Some(params) => {
                self.mz_delta_model.values().append_slice(&params);
                self.mz_delta_model.append(true);
            }
            _ => {
                self.mz_delta_model.append_null();
            }
        };

        for e in self.extra.iter_mut() {
            match e {
                SpectrumVisitor::Description(builder) => {
                    if builder.append_value(item.description()) {
                        self.curies_to_mask
                            .extend(builder.associated_curie_to_skip());
                    }
                }
            }
        }

        self.curies_to_mask
            .extend_from_slice(BUILTIN_SPECTRUM_PARAMS);
        // VENDORED PATCH (Draft 6, metadata-tables.md): any spectrum type in the column (SRM, CNL,
        // the generic "mass spectrum", ...), not only MS1/MSn, stays out of `parameters`.
        self.curies_to_mask.push(spectrum_type);

        // VENDORED PATCH (Draft 6 spectra.md:16-19): a spectrum centroided in m/z whose peaks carry
        // a per-peak ion mobility array states its frame representation. Nothing here picks ion
        // mobility peaks, so the frame is profiled in ion mobility (MS:1003440), unless the input
        // states a representation itself.
        let frame = (super::base::peaks_carry_ion_mobility(item)
            && !item.params().iter().any(|p| {
                matches!(p.curie(), Some(c) if c == curie!(MS:1003439) || c == curie!(MS:1003440) || c == curie!(MS:1003441))
            }))
        .then(|| Param::builder().name("ion mobility profile frame").curie(curie!(MS:1003440)).build());

        self.parameters
            .append_iter(item.params().iter().filter(|p| {
                if let Some(c) = p.curie() {
                    !self.curies_to_mask.contains(&c)
                } else {
                    p.name != crate::param::ENTITY_PROCESSING_PARAM
                }
            }).chain(frame.as_ref()));
        self.curies_to_mask.clear();
        true
    }
}

impl ArrayBuilder for SpectrumDetailsBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let schema = self.fields();

        let mut arrays: Vec<ArrayRef> = vec![
            finish_it!(self.index),
            finish_it!(self.id),
            finish_it!(self.ms_level),
            finish_it!(self.time),
            finish_it!(self.polarity),
            self.spectrum_representation.finish(),
            self.spectrum_type.finish(),
            finish_it!(self.lowest_observed_mz),
            finish_it!(self.highest_observed_mz),
            finish_it!(self.number_of_data_points),
            finish_it!(self.number_of_peaks),
            finish_it!(self.base_peak_mz),
            finish_it!(self.base_peak_intensity),
            finish_it!(self.total_ion_current),
            finish_it!(self.data_processing_id),
            self.parameters.finish(),
            finish_it!(self.auxiliary_arrays),
            finish_it!(self.number_of_auxiliary_arrays),
            finish_it!(self.mz_delta_model),
        ];

        finish_extra!(self, arrays);

        Arc::new(StructArray::new(schema.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let schema = self.fields();

        let mut arrays: Vec<ArrayRef> = vec![
            finish_cloned!(self.index),
            finish_cloned!(self.id),
            finish_cloned!(self.ms_level),
            finish_cloned!(self.time),
            finish_cloned!(self.polarity),
            self.spectrum_representation.finish_cloned(),
            self.spectrum_type.finish_cloned(),
            finish_cloned!(self.lowest_observed_mz),
            finish_cloned!(self.highest_observed_mz),
            finish_cloned!(self.number_of_data_points),
            finish_cloned!(self.number_of_peaks),
            finish_cloned!(self.base_peak_mz),
            finish_cloned!(self.base_peak_intensity),
            finish_cloned!(self.total_ion_current),
            finish_cloned!(self.data_processing_id),
            self.parameters.finish_cloned(),
            finish_cloned!(self.auxiliary_arrays),
            finish_cloned!(self.number_of_auxiliary_arrays),
            finish_cloned!(self.mz_delta_model),
        ];

        finish_cloned_extra!(self, arrays);

        Arc::new(StructArray::new(schema.into(), arrays, None))
    }
}

#[derive(Debug)]
pub struct SpectrumBuilder {
    spectrum_index_counter: u64,
    precursor_index_counter: u64,
    scan_index_counter: u64,
    pub(crate) spectrum: SpectrumDetailsBuilder,
    pub(crate) scan: ScanBuilder,
    pub(crate) precursor: PrecursorBuilder,
    pub(crate) selected_ion: SelectedIonBuilder,
    /// VENDORED PATCH (mzPeakConverter, Draft 6): the SRM/MRM products (Q3 windows) of each
    /// spectrum. mzdata's `SpectrumDescription` has no products, so the caller hands them over with
    /// [`SpectrumBuilder::append_product`] right after the spectrum. Same builder and schema as the
    /// chromatogram products.
    product: ProductBuilder,
    product_index_counter: u64,
    id_to_index: HashMap<String, u64>,
    /// Each spectrum's OWN precursors (its own selections, not the replicated chain), by index, so an
    /// MSn spectrum can replicate its parents' chains however far back they are (Draft 6: "the writer
    /// MUST replicate the chain of selected ions from previous MS levels"). The chain itself is
    /// walked parent by parent, so every selection is held once. Cost: one `Precursor` per stated
    /// precursor of the run, kept to the end (like `id_to_index`).
    own_precursors: HashMap<u64, Vec<mzdata::spectrum::Precursor>>,
}

impl Default for SpectrumBuilder {
    fn default() -> Self {
        Self {
            spectrum_index_counter: 0,
            precursor_index_counter: 0,
            scan_index_counter: 0,
            spectrum: SpectrumDetailsBuilder::default(),
            scan: ScanBuilder::default(),
            precursor: PrecursorBuilder::for_spectra(),
            selected_ion: SelectedIonBuilder::for_spectra(),
            product: ProductBuilder::default(),
            product_index_counter: 0,
            id_to_index: HashMap::new(),
            own_precursors: HashMap::new(),
        }
    }
}

/// The same selection: same parent reference, isolation window and selected ions. What a read-back
/// archive restates of a replicated row; not `==`, which also compares params a reader may add.
fn same_selection(a: &mzdata::spectrum::Precursor, b: &mzdata::spectrum::Precursor) -> bool {
    let (wa, wb) = (&a.isolation_window, &b.isolation_window);
    a.precursor_id == b.precursor_id
        && (wa.target, wa.lower_bound, wa.upper_bound) == (wb.target, wb.lower_bound, wb.upper_bound)
        && a.ions.len() == b.ions.len()
        && a.ions.iter().zip(&b.ions).all(|(x, y)| x.mz == y.mz && x.charge == y.charge)
}

impl SpectrumBuilder {
    /// The index of the earlier spectrum `p` was selected from, if it is in this file.
    fn parent_of(&self, p: &mzdata::spectrum::Precursor, me: u64) -> Option<u64> {
        p.precursor_id
            .as_ref()
            .and_then(|s| self.id_to_index.get(s))
            .copied()
            .filter(|&i| i < me)
    }

    /// The rows the precursors `own` of spectrum `me` must replicate, in descending MS level order:
    /// for each distinct parent (first reference first) its own precursors, then its ancestors.
    /// Several selections from one parent (SPS, co-isolation) replicate that parent's chain once;
    /// a parent with several selections contributes all of them.
    fn ancestors(&self, own: &[&mzdata::spectrum::Precursor], me: u64) -> Vec<mzdata::spectrum::Precursor> {
        let mut parents: Vec<u64> = Vec::new();
        for p in own {
            if let Some(i) = self.parent_of(p, me) {
                if !parents.contains(&i) {
                    parents.push(i);
                }
            }
        }
        let mut out = Vec::new();
        for i in parents {
            if let Some(theirs) = self.own_precursors.get(&i) {
                out.extend(theirs.iter().cloned());
                let theirs: Vec<_> = theirs.iter().collect();
                out.extend(self.ancestors(&theirs, i));
            }
        }
        out
    }

    pub fn spectrum_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.spectrum.map_metadata_columns()
    }

    pub fn scan_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.scan.map_metadata_columns()
    }

    /// The ids of the spectra appended so far, in no particular order.
    pub fn spectrum_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.id_to_index.keys().map(String::as_str)
    }

    pub fn precursor_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.precursor.map_metadata_columns()
    }

    pub fn selected_ion_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.selected_ion.map_metadata_columns()
    }

    /// Calls [`ArrayBuilder::finish`] on the `spectrum` facet, consuming the
    /// accumulated arrays to build the table as a [`StructArray`].
    pub fn finish_spectrum(&mut self) -> ArrayRef {
        self.spectrum.finish()
    }

    /// Calls [`ArrayBuilder::finish`] on the `scan` facet, consuming the
    /// accumulated arrays to build the table as a [`StructArray`].
    pub fn finish_scan(&mut self) -> ArrayRef {
        self.scan.finish()
    }

    /// Calls [`ArrayBuilder::finish`] on the `precursor` facet, consuming the
    /// accumulated arrays to build the table as a [`StructArray`].
    pub fn finish_precursor(&mut self) -> ArrayRef {
        self.precursor.finish()
    }

    /// Calls [`ArrayBuilder::finish`] on the `selected_ion` facet, consuming the
    /// accumulated arrays to build the table as a [`StructArray`].
    pub fn finish_selected_ion(&mut self) -> ArrayRef {
        self.selected_ion.finish()
    }

    pub fn product(&self) -> &ProductBuilder {
        &self.product
    }

    pub fn product_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.product.map_metadata_columns()
    }

    pub fn finish_product(&mut self) -> ArrayRef {
        self.product.finish()
    }

    /// Append the Q3 selections of the last spectrum. The caller supplies the precursor only
    /// when the source explicitly stated it.
    pub fn append_product(&mut self, product: &crate::reader::SpectrumProduct) {
        let Some(source) = self.spectrum_index_counter.checked_sub(1) else { return };
        self.product.source_index.append_value(source);
        self.product.precursor_index.append_option(product.precursor_index);
        self.product.product_index.append_value(self.product_index_counter);
        let window = &mut self.product.isolation_window;
        window.target.append_option(product.target.map(|v| v as f32));
        window.lower_bound.append_option(product.lower_offset.map(|v| v as f32));
        window.upper_bound.append_option(product.upper_offset.map(|v| v as f32));
        window.parameters.append_iter(&product.window_parameters);
        self.product.parameters.append_iter(&product.parameters);
        self.product.window_validity.append(product.window_present);
        self.product_index_counter += 1;
    }

    pub fn add_visitors_from(&mut self, visitors: SpectrumFieldVisitors) {
        self.spectrum.extend_extra_fields(visitors.spectrum_fields);
        self.scan.extend_extra_fields(visitors.spectrum_scan_fields);
        self.selected_ion
            .extend_extra_fields(visitors.spectrum_selected_ion_fields);
        self.precursor
            .extend_extra_activation_fields(visitors.spectrum_activation_fields);
    }

    /// Adds extra [`CustomBuilderFromParameter`] visitors to the `scan` facet that convert the `IMS:1000050|position x`
    /// and `IMS:1000051|position y` [`Param`] into columns. If these parameters are not present, those columns will contain `null`s.
    ///
    /// DELIBERATE DEVIATION (not upstream): the columns are named `position_x` / `position_y`, as the imaging profile
    /// (HUPO-PSI/mzPeak-specification#24) requires, not the inflected `opt_IMS_1000050_position_x`. The column mapping
    /// still names each term, and the param name stays the term's own.
    pub fn add_imaging_position_visitors(&mut self) {
        let visitors = [
            imaging_position(mzdata::curie!(IMS:1000050), "position x", "position_x"),
            imaging_position(mzdata::curie!(IMS:1000051), "position y", "position_y"),
        ]
        .map(|v| Box::new(v) as Box<dyn StructVisitorBuilder<mzdata::spectrum::ScanEvent>>);
        self.scan.extend_extra_fields(visitors);
    }

    /// Position z (`IMS:1000052`, column `position_z`), for imaging inputs that state one. DELIBERATE DEVIATION (not
    /// upstream): a separate call so archives without a z coordinate get no column of nulls.
    pub fn add_imaging_position_z_visitor(&mut self) {
        let z: Box<dyn StructVisitorBuilder<mzdata::spectrum::ScanEvent>> =
            Box::new(imaging_position(mzdata::curie!(IMS:1000052), "position z", "position_z"));
        self.scan.extend_extra_fields([z]);
    }

    pub fn append_value<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &mut self,
        item: &S,
        entry_derived_metadata: EntryMetadataDerivedFromData,
    ) -> bool {
        self.id_to_index
            .insert(item.id().to_string(), self.spectrum_index_counter);
        let out =
            self.spectrum
                .append_value(self.spectrum_index_counter, item, entry_derived_metadata);
        for s in item.acquisition().scans.iter() {
            self.scan
                .append_value(&(self.spectrum_index_counter, self.scan_index_counter, s));
            self.scan_index_counter += 1;
        }
        // MSn: the spectrum's own precursors (highest MS level first), then the replicated chain. An
        // archive read back already states the chain: if, for some prefix of the given precursors,
        // the rest is exactly that prefix's chain, the prefix is the spectrum's own and nothing is
        // added. Otherwise all given precursors are its own and their chain is appended.
        let me = self.spectrum_index_counter;
        let given: Vec<&mzdata::spectrum::Precursor> = item.precursor_iter().collect();
        // MS2 from an MS1 (no chain to owe): skip the O(n²) prefix search, e.g. for PASEF frames.
        let has_chain = given.iter().any(|p| {
            self.parent_of(p, me).is_some_and(|i| self.own_precursors.contains_key(&i))
        });
        let own_len = (1..given.len())
            .filter(|_| has_chain)
            .find(|&k| {
                let anc = self.ancestors(&given[..k], me);
                anc.len() == given.len() - k
                    && anc.iter().zip(&given[k..]).all(|(a, b)| same_selection(a, b))
            })
            .unwrap_or(given.len());
        let replicated = if own_len == given.len() {
            self.ancestors(&given, me)
        } else {
            Vec::new()
        };
        if own_len > 0 {
            self.own_precursors
                .insert(me, given[..own_len].iter().map(|p| (*p).clone()).collect());
        }
        let selections = given.iter().copied().chain(replicated.iter());
        // Preserve grouping even if a later filter removes every parent FK.
        let needs_ordinals = given.len() + replicated.len() > 1
            && selections.clone().any(|p| p.ions.len() != 1);
        for (ordinal, precursor) in selections.enumerate() {
            let owner = needs_ordinals.then(|| u32::try_from(ordinal).expect("too many precursor selections"));
            let precursor_index = precursor
                .precursor_id
                .as_ref()
                .and_then(|s| self.id_to_index.get(s))
                .copied();
            let classified = ActivationBuilder::classify_unstated_method(&precursor.activation)
                .map(|activation| {
                    let mut p = precursor.clone();
                    p.activation = activation;
                    p
                });
            let precursor = classified.as_ref().unwrap_or(precursor);
            // VENDORED PATCH (Draft 6 spectra.md:287-289): a precursor spectrum outside the archive
            // gets its MS level, one below the spectrum's (at least 1), when that is unambiguous: an
            // MS2, or a spectrum with a single precursor row. A level the source states for the
            // precursor's spectrum (ProteoWizard: a `ms level` userParam in the isolation window,
            // which mzdata keeps among the window's parameters), below the spectrum's own, is written
            // instead (census 2026-12-03: an MS3's unlinked rows are not all n−1).
            let level = item.ms_level();
            let stated = crate::param::stated_precursor_ms_level(&precursor.isolation_window)
                .filter(|&l| l > 0 && l < level);
            let unlinked_level = (precursor_index.is_none()
                && level > 0
                && (stated.is_some() || level <= 2 || given.len() + replicated.len() == 1))
                .then(|| stated.unwrap_or_else(|| level.saturating_sub(1).max(1)));
            self.precursor.append_with_ms_level(
                &(self.spectrum_index_counter, precursor_index, precursor),
                unlinked_level,
            );
            for ion in precursor.iter() {
                self.selected_ion.append_value(&(
                    self.spectrum_index_counter,
                    precursor_index,
                    owner,
                    ion,
                ));
            }
            self.precursor_index_counter += 1;
        }
        self.spectrum_index_counter += 1;
        out
    }

    pub fn add_spectrum_param_field<T: StructVisitorBuilder<SpectrumDescription>>(
        &mut self,
        visitor: T,
    ) {
        self.spectrum
            .extra
            .push(SpectrumVisitor::Description(Box::new(visitor)));
    }

    pub fn add_selected_ion_field(
        &mut self,
        visitor: impl StructVisitorBuilder<mzdata::spectrum::SelectedIon>,
    ) {
        self.selected_ion.extra.push(Box::new(visitor));
    }

    pub fn add_scan_field(
        &mut self,
        visitor: impl StructVisitorBuilder<mzdata::spectrum::ScanEvent>,
    ) {
        self.scan.extra.push(Box::new(visitor));
    }

    pub fn add_activation_field<T: StructVisitorBuilder<mzdata::spectrum::Activation>>(
        &mut self,
        builder: Box<T>,
    ) {
        self.precursor.activation.extra.push(builder);
    }

    pub fn index_counter(&self) -> u64 {
        self.spectrum_index_counter
    }

    pub fn precursor_index_counter(&self) -> u64 {
        self.precursor_index_counter
    }

    pub fn scan_index_counter(&self) -> u64 {
        self.scan_index_counter
    }

    fn check_lengths_equal(&self) -> bool {
        let n = self
            .spectrum
            .len()
            .max(self.scan.len())
            .max(self.precursor.len())
            .max(self.selected_ion.len());
        self.spectrum.len() == n
            && self.scan.len() == n
            && self.precursor.len() == n
            && self.selected_ion.len() == n
    }

    pub fn equalize_lengths(&mut self) {
        let n = self
            .spectrum
            .len()
            .max(self.scan.len())
            .max(self.precursor.len())
            .max(self.selected_ion.len());

        while n > self.spectrum.len() {
            self.spectrum.append_null();
        }

        while n > self.scan.len() {
            self.scan.append_null();
        }

        while n > self.precursor.len() {
            self.precursor.append_null();
        }

        while n > self.selected_ion.len() {
            self.selected_ion.append_null();
        }
    }

    pub fn spectrum(&self) -> &SpectrumDetailsBuilder {
        &self.spectrum
    }

    pub fn scan(&self) -> &ScanBuilder {
        &self.scan
    }

    pub fn precursor(&self) -> &PrecursorBuilder {
        &self.precursor
    }

    pub fn selected_ion(&self) -> &SelectedIonBuilder {
        &self.selected_ion
    }

    /// Get a mutable reference to the builder of the `scan` facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn scan_mut(&mut self) -> &mut ScanBuilder {
        &mut self.scan
    }

    /// Get a mutable reference to the builder of the `precursor` facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn precursor_mut(&mut self) -> &mut PrecursorBuilder {
        &mut self.precursor
    }

    /// Get a mutable reference to the builder of the `selected_ion` facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn selected_ion_mut(&mut self) -> &mut SelectedIonBuilder {
        &mut self.selected_ion
    }

    /// Get a mutable reference to the builder of the `spectrum` facet, the primary metadata.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn spectrum_mut(&mut self) -> &mut SpectrumDetailsBuilder {
        &mut self.spectrum
    }
}

impl VisitorBase for SpectrumBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!(SPECTRUM, self.spectrum.as_struct_type()),
            field!(SCAN, self.scan.as_struct_type()),
            field!(PRECURSOR, self.precursor.as_struct_type()),
            field!(SELECTED_ION, self.selected_ion.as_struct_type()),
        ]
    }

    fn append_null(&mut self) {
        self.spectrum.append_null();
        self.scan.append_null();
        self.precursor.append_null();
        self.selected_ion.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl ArrayBuilder for SpectrumBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.spectrum.len()
    }

    fn finish(&mut self) -> ArrayRef {
        self.equalize_lengths();

        let fields = self.fields();
        let arrays = vec![
            self.spectrum.finish(),
            self.scan.finish(),
            self.precursor.finish(),
            self.selected_ion.finish(),
        ];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        assert!(
            self.check_lengths_equal(),
            "Verify all facets are of equal length, call `equalize_lengths` first!"
        );
        let arrays = vec![
            self.spectrum.finish_cloned(),
            self.scan.finish_cloned(),
            self.precursor.finish_cloned(),
            self.selected_ion.finish_cloned(),
        ];
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }
}

#[derive(Debug, Default)]
pub struct ChromatogramDetailsBuilder {
    index: UInt64Builder,
    id: LargeStringBuilder,
    polarity: Int8Builder,
    chromatogram_type: CURIEBuilder,

    data_processing_ref: LargeStringBuilder,
    parameters: ParamListBuilder,
    auxiliary_arrays: LargeListBuilder<AuxiliaryArrayBuilder>,
    number_of_auxiliary_arrays: UInt32Builder,
    number_of_data_points: UInt64Builder,

    extra: Vec<Box<dyn StructVisitorBuilder<Chromatogram>>>,
    curies_to_mask: Vec<CURIE>,
}

impl ChromatogramDetailsBuilder {
    fn append_value(
        &mut self,
        index: u64,
        item: &Chromatogram,
        auxiliary_arrays: Option<Vec<AuxiliaryArray>>,
    ) -> bool {
        self.index.append_value(index);
        self.id.append_value(item.id());
        // `scan_polarity` is defined as 1, -1 or null — 0 is not a legal value (see
        // docs/schemas/chromatograms.md). Mirror the spectrum path, which already appends an option.
        self.polarity.append_option(match item.polarity() {
            ScanPolarity::Positive => Some(1),
            ScanPolarity::Negative => Some(-1),
            ScanPolarity::Unknown => None,
        });
        // The column must hold a CHILD of MS:1000626, never the abstract parent itself. mzdata maps
        // an unknown chromatogram type onto the parent term, so write null rather than a value the
        // `chromatogram_must` placement rule rejects.
        // VENDORED PATCH: mzdata 0.66's `to_curie` writes the selected ion monitoring and selected
        // reaction monitoring chromatograms as MS:1000472 and MS:1000473, which PSI-MS defines as
        // two Agilent instruments; the chromatogram terms are MS:1001472 and MS:1001473, the ones its
        // own `from_accession` reads back. Every SIM/SRM trace was stored under an instrument name.
        let ctype = match item.chromatogram_type() {
            mzdata::spectrum::ChromatogramType::SelectedIonMonitoringChromatogram => mzdata::curie!(MS:1001472),
            mzdata::spectrum::ChromatogramType::SelectedReactionMonitoringChromatogram => mzdata::curie!(MS:1001473),
            other => other.to_curie(),
        };
        // VENDORED PATCH (census review 2026-12-03): a chromatogram type mzdata's enum does not
        // name (MS:1000810 ion current chromatogram, MS:4000025, …) is still the row's type: the
        // first parameter whose term is a child of MS:1000626 (the converter's `has_type` agrees).
        let ctype = if ctype == mzdata::curie!(MS:1000626) {
            item.params()
                .iter()
                .filter_map(|p| p.curie())
                .find(|c| mzdata::params::MSVocabulary::is_child_of(*c, mzdata::curie!(MS:1000626)))
                .unwrap_or(ctype)
        } else {
            ctype
        };
        if ctype == mzdata::curie!(MS:1000626) {
            self.chromatogram_type.append_null();
        } else {
            self.chromatogram_type.append_value(&ctype);
            // VENDORED PATCH (Draft 6, metadata-tables.md): a term in the type column MUST NOT also
            // be in `parameters`.
            self.curies_to_mask.push(ctype);
        }
        append_processing_reference(&mut self.data_processing_ref, item.params());

        if let Some(aux_arrays) = auxiliary_arrays {
            self.number_of_auxiliary_arrays
                .append_value(aux_arrays.len() as u32);
            let b = self.auxiliary_arrays.values();
            for a in aux_arrays {
                b.append_value(&a);
            }
            self.auxiliary_arrays.append(true);
        } else {
            self.number_of_auxiliary_arrays.append_value(0);
            self.auxiliary_arrays.append_null();
        }

        let n_pts = item.time().map(|a| a.len() as u64).ok();
        self.number_of_data_points.append_option(n_pts);

        for e in self.extra.iter_mut() {
            if e.append_value(item) {
                self.curies_to_mask.extend(e.associated_curie_to_skip());
            }
        }
        self.parameters
            .append_iter(item.params().iter().filter(|p| {
                if let Some(c) = p.curie() {
                    !self.curies_to_mask.contains(&c)
                } else {
                    p.name != crate::param::ENTITY_PROCESSING_PARAM
                }
            }));
        self.curies_to_mask.clear();
        true
    }
}

impl VisitorBase for ChromatogramDetailsBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("index", DataType::UInt64),
            field!("id", DataType::LargeUtf8),
            field!("scan_polarity", DataType::Int8),
            field!("chromatogram_type", self.chromatogram_type.as_struct_type()),
            field!("data_processing_id", DataType::LargeUtf8),
            field!("number_of_data_points", DataType::UInt64),
        ];
        fields.extend(self.parameters.fields());
        fields.extend([
            field!(
                "auxiliary_arrays",
                DataType::LargeList(field!(
                    "item",
                    self.auxiliary_arrays.values_ref().as_struct_type()
                ))
            ),
            field!("number_of_auxiliary_arrays", DataType::UInt32),
        ]);
        for e in self.extra.iter() {
            fields.extend(e.fields())
        }
        fields
    }

    fn append_null(&mut self) {
        self.index.append_null();
        self.id.append_null();
        self.polarity.append_null();
        self.chromatogram_type.append_null();
        self.data_processing_ref.append_null();
        self.number_of_data_points.append_null();
        self.auxiliary_arrays.append_null();
        self.number_of_auxiliary_arrays.append_null();
        for e in self.extra.iter_mut() {
            e.append_null();
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols = Vec::new();
        let fields = self.fields();

        cols.extend([
            metacol!("scan polarity", [fields[2].name()], curie!(MS:1000465)),
            metacol!("chromatogram type", [fields[3].name()], curie!(MS:1000626))
                .with_term_marker(true),
            metacol!(
                "number of data points",
                [fields[5].name()],
                curie!(MS:1003060)
            ),
        ]);
        for e in self.extra.iter() {
            cols.extend(e.map_metadata_columns());
        }
        cols
    }
}

impl ArrayBuilder for ChromatogramDetailsBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();

        let mut arrays = vec![
            finish_it!(self.index),
            finish_it!(self.id),
            finish_it!(self.polarity),
            self.chromatogram_type.finish(),
            finish_it!(self.data_processing_ref),
            finish_it!(self.number_of_data_points),
            self.parameters.finish(),
            finish_it!(self.auxiliary_arrays),
            finish_it!(self.number_of_auxiliary_arrays),
        ];

        finish_extra!(self, arrays);

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();

        let mut arrays = vec![
            finish_cloned!(self.index),
            finish_cloned!(self.id),
            finish_cloned!(self.polarity),
            self.chromatogram_type.finish_cloned(),
            finish_cloned!(self.data_processing_ref),
            finish_cloned!(self.number_of_data_points),
            self.parameters.finish_cloned(),
            finish_cloned!(self.auxiliary_arrays),
            finish_cloned!(self.number_of_auxiliary_arrays),
        ];

        finish_cloned_extra!(self, arrays);

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }
}

/// VENDORED PATCH (mzPeakConverter, Draft 6): the `products` facet of a chromatogram — an SRM/MRM
/// transition's Q3 isolation window. Upstream wrote no products table, so every transition's product
/// m/z was gone from the archive and from its mzML export. The schema is the spectrum products
/// schema: `source_index` the chromatogram, `precursor_index` the precursor's (normally null),
/// `product_index` 0-based over all rows, `isolation_window` the window.
#[derive(Debug)]
pub struct ProductBuilder {
    source_index: UInt64Builder,
    precursor_index: UInt64Builder,
    product_index: UInt64Builder,
    isolation_window: IsolationWindowBuilder,
    window_validity: arrow::array::NullBufferBuilder,
    parameters: ParamListBuilder,
}

impl Default for ProductBuilder {
    fn default() -> Self {
        Self {
            source_index: Default::default(),
            precursor_index: Default::default(),
            product_index: Default::default(),
            isolation_window: Default::default(),
            window_validity: arrow::array::NullBufferBuilder::new(0),
            parameters: Default::default(),
        }
    }
}

impl ArrayBuilder for ProductBuilder {
    fn len(&self) -> usize {
        self.source_index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();
        let arrays = vec![
            finish_it!(self.source_index),
            finish_it!(self.precursor_index),
            finish_it!(self.product_index),
            self.isolation_window.finish(),
            self.parameters.finish(),
        ];
        Self::finish_with_validity(fields, arrays, self.window_validity.finish())
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        let arrays = vec![
            finish_cloned!(self.source_index),
            finish_cloned!(self.precursor_index),
            finish_cloned!(self.product_index),
            self.isolation_window.finish_cloned(),
            self.parameters.finish_cloned(),
        ];
        Self::finish_with_validity(fields, arrays, self.window_validity.finish_cloned())
    }

    anyways!();
}

impl StructVisitor<(u64, Option<u64>, u64, &mzdata::spectrum::Product)> for ProductBuilder {
    fn append_value(&mut self, item: &(u64, Option<u64>, u64, &mzdata::spectrum::Product)) -> bool {
        let (i, j, k, item) = item;
        self.source_index.append_value(*i);
        self.precursor_index.append_option(*j);
        self.product_index.append_value(*k);
        self.isolation_window.append_value(&item.isolation_window);
        self.parameters.append_empty();
        self.window_validity.append_non_null();
        true
    }
}

impl VisitorBase for ProductBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!("source_index", DataType::UInt64),
            field!("precursor_index", DataType::UInt64),
            field!("product_index", DataType::UInt64),
            field!("isolation_window", self.isolation_window.as_struct_type()),
            self.parameters.fields().remove(0),
        ]
    }

    fn append_null(&mut self) {
        self.source_index.append_null();
        self.precursor_index.append_null();
        self.product_index.append_null();
        self.isolation_window.append_null();
        self.parameters.append_null();
        self.window_validity.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols = Vec::new();
        for mut col in self.isolation_window.map_metadata_columns() {
            col.path.insert(0, "isolation_window".into());
            cols.push(col);
        }
        cols
    }
}


impl ProductBuilder {
    fn finish_with_validity(
        fields: Vec<FieldRef>,
        mut arrays: Vec<ArrayRef>,
        validity: Option<arrow::buffer::NullBuffer>,
    ) -> ArrayRef {
        if validity.is_some() {
            let window = arrays[3].as_any().downcast_ref::<StructArray>().expect("isolation window struct");
            arrays[3] = Arc::new(StructArray::new(window.fields().clone(), window.columns().to_vec(), validity));
        }
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }
}

#[derive(Default, Debug)]
pub struct ChromatogramBuilder {
    chromatogram_index_counter: u64,
    precursor_index_counter: u64,
    chromatogram: ChromatogramDetailsBuilder,
    precursor: PrecursorBuilder,
    selected_ion: SelectedIonBuilder,
    product: ProductBuilder,
    product_index_counter: u64,
    id_to_index: HashMap<String, u64>,
}

impl VisitorBase for ChromatogramBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!(CHROMATOGRAM, self.chromatogram.as_struct_type()),
            field!(PRECURSOR, self.precursor.as_struct_type()),
            field!(SELECTED_ION, self.selected_ion.as_struct_type()),
        ]
    }

    fn append_null(&mut self) {
        self.chromatogram.append_null();
        self.precursor.append_null();
        self.selected_ion.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl ChromatogramBuilder {
    pub fn chromatogram_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.chromatogram.map_metadata_columns()
    }

    pub fn precursor_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.precursor.map_metadata_columns()
    }

    pub fn selected_ion_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.selected_ion.map_metadata_columns()
    }

    pub fn finish_chromatogram(&mut self) -> ArrayRef {
        self.chromatogram.finish()
    }

    pub fn finish_precursor(&mut self) -> ArrayRef {
        self.precursor.finish()
    }

    pub fn finish_selected_ion(&mut self) -> ArrayRef {
        self.selected_ion.finish()
    }

    pub fn product_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.product.map_metadata_columns()
    }

    pub fn finish_product(&mut self) -> ArrayRef {
        self.product.finish()
    }

    pub fn product(&self) -> &ProductBuilder {
        &self.product
    }

    pub fn precursor(&self) -> &PrecursorBuilder {
        &self.precursor
    }

    pub fn selected_ion(&self) -> &SelectedIonBuilder {
        &self.selected_ion
    }

    pub fn chromatogram(&self) -> &ChromatogramDetailsBuilder {
        &self.chromatogram
    }

    pub fn append_value(
        &mut self,
        item: &Chromatogram,
        auxiliary_arrays: Option<Vec<AuxiliaryArray>>,
    ) -> bool {
        self.id_to_index
            .insert(item.id().to_string(), self.chromatogram_index_counter);
        let out =
            self.chromatogram
                .append_value(self.chromatogram_index_counter, item, auxiliary_arrays);
        // A product belongs to the chromatogram's precursor: the same `precursor_index` (a
        // chromatogram index, normally null).
        let first_precursor_index = item
            .precursor_iter()
            .next()
            .and_then(|p| p.precursor_id.as_ref())
            .and_then(|s| self.id_to_index.get(s).copied());
        for product in item.description().products.iter() {
            self.product.append_value(&(
                self.chromatogram_index_counter,
                first_precursor_index,
                self.product_index_counter,
                product,
            ));
            self.product_index_counter += 1;
        }
        for precursor in item.precursor_iter() {
            let precursor_index = precursor
                .precursor_id
                .as_ref()
                .and_then(|s| self.id_to_index.get(s).copied());
            self.precursor.append_value(&(
                self.chromatogram_index_counter,
                precursor_index,
                precursor,
            ));
            for ion in precursor.iter() {
                self.selected_ion.append_value(&(
                    self.chromatogram_index_counter,
                    precursor_index,
                    None,
                    ion,
                ));
            }
            self.precursor_index_counter += 1;
        }
        self.chromatogram_index_counter += 1;
        out
    }

    pub fn index_counter(&self) -> u64 {
        self.chromatogram_index_counter
    }

    pub fn precursor_index_counter(&self) -> u64 {
        self.precursor_index_counter
    }

    pub fn add_activation_field<T: StructVisitorBuilder<mzdata::spectrum::Activation>>(
        &mut self,
        builder: Box<T>,
    ) {
        self.precursor.activation.extra.push(builder);
    }

    /// Get a mutable reference to the builder of the `chromatogram` facet, the primary metadata facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn chromatogram_mut(&mut self) -> &mut ChromatogramDetailsBuilder {
        &mut self.chromatogram
    }

    /// Get a mutable reference to the builder of the `precursor` facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn precursor_mut(&mut self) -> &mut PrecursorBuilder {
        &mut self.precursor
    }

    /// Get a mutable reference to the builder of the `selected_ion` facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn selected_ion_mut(&mut self) -> &mut SelectedIonBuilder {
        &mut self.selected_ion
    }
}

impl ArrayBuilder for ChromatogramBuilder {
    fn len(&self) -> usize {
        self.chromatogram.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let fields = self.fields();
        let n = self
            .chromatogram
            .len()
            .max(self.precursor.len())
            .max(self.selected_ion.len());

        while n > self.chromatogram.len() {
            self.chromatogram.append_null();
        }

        while n > self.precursor.len() {
            self.precursor.append_null();
        }

        while n > self.selected_ion.len() {
            self.selected_ion.append_null();
        }

        let arrays = vec![
            self.chromatogram.finish(),
            self.precursor.finish(),
            self.selected_ion.finish(),
        ];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        todo!()
    }

    anyways!();
}

#[derive(Debug, Default)]
pub struct WavelengthSpectrumDetailsBuilder {
    index: UInt64Builder,
    id: LargeStringBuilder,
    time: Float64Builder,
    spectrum_type: CURIEBuilder,
    spectrum_representation: CURIEBuilder,
    lowest_observed_wavelength: Float64Builder,
    highest_observed_wavelength: Float64Builder,
    number_of_data_points: UInt64Builder,
    base_peak_mz: Float64Builder,
    base_peak_intensity: Float32Builder,
    total_ion_current: Float32Builder,
    data_processing_ref: LargeStringBuilder,
    parameters: ParamListBuilder,
    auxiliary_arrays: LargeListBuilder<AuxiliaryArrayBuilder>,
    number_of_auxiliary_arrays: UInt32Builder,
    extra: Vec<SpectrumVisitor>,

    curies_to_mask: Vec<mzdata::params::CURIE>,
}

impl WavelengthSpectrumDetailsBuilder {
    pub fn extend_extra_fields(&mut self, iter: impl IntoIterator<Item = SpectrumVisitor>) {
        self.extra.extend(iter);
    }

    fn raw_summaries<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &self,
        item: &S,
    ) -> mzdata::spectrum::SpectrumSummary {
        let mut summaries: mzdata::spectrum::SpectrumSummary = Default::default();
        if let Some(arrays) = item.raw_arrays() {
            if let Some(waves) = arrays
                .get(&ArrayType::WavelengthArray)
                .and_then(|v| v.to_f32().ok())
            {
                let intensities = arrays.intensities().unwrap();
                summaries.count = waves.len();

                if !waves.is_empty() && !intensities.is_empty() {
                    summaries.tic = 0.0;
                    for (i, int) in intensities.iter().copied().enumerate() {
                        if summaries.base_peak.intensity < int {
                            summaries.base_peak.intensity = int;
                            summaries.base_peak.mz = waves[i] as f64;
                        }
                        summaries.tic += int;
                    }
                    summaries.mz_range.0 = *waves.first().unwrap() as f64;
                    summaries.mz_range.1 = *waves.last().unwrap() as f64;
                }
            }
        }
        summaries
    }

    pub fn append_value<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &mut self,
        index: u64,
        item: &S,
        auxiliary_arrays: Option<Vec<AuxiliaryArray>>,
    ) -> bool {
        self.curies_to_mask.clear();

        let summaries = self.raw_summaries(item);

        let n_pts = summaries.len();
        let base_peak_mz = if n_pts > 0 {
            Some(summaries.base_peak.mz)
        } else {
            None
        };
        let base_peak_intensity = if n_pts > 0 {
            Some(summaries.base_peak.intensity)
        } else {
            None
        };

        // Same defence in depth as `SpectrumDetailsBuilder::append_value`, gated on the same CAUSE:
        // arrays that carry signal on an axis this builder cannot read (no `wavelength array`), so
        // the derived summary folds to 0. Fall back to the explicit MS:1000285 / MS:1000504 /
        // MS:1000505 params rather than shipping a hard 0. A genuinely empty spectrum has an empty
        // intensity array, so the gate is false and it keeps tic = 0 with a null base peak — even
        // if its source header states a TIC.
        let wave_less_signal = item.raw_arrays().is_some_and(|a| {
            a.get(&ArrayType::WavelengthArray).is_none()
                && a.intensities().is_ok_and(|i| !i.is_empty())
        });
        let finite_pos = |v: f64| v.is_finite() && v > 0.0;
        let param_f64 = |c: CURIE| {
            item.get_param_by_curie(&c)
                .and_then(|p| p.to_f64().ok())
                .filter(|v| finite_pos(*v))
        };
        let (base_peak_mz, base_peak_intensity, tic) = if n_pts == 0 && wave_less_signal {
            let (bp_mz, bp_int) = match (param_f64(curie!(MS:1000504)), param_f64(curie!(MS:1000505)))
            {
                (Some(mz), Some(int)) => (Some(mz), Some(int as f32)),
                _ => (base_peak_mz, base_peak_intensity),
            };
            let tic = param_f64(curie!(MS:1000285))
                .map(|v| v as f32)
                .unwrap_or(summaries.tic);
            (bp_mz, bp_int, tic)
        } else {
            (base_peak_mz, base_peak_intensity, summaries.tic)
        };

        let spectrum_type = item
            .spectrum_type()
            .map(|t| crate::CURIE::from(t.to_param().curie().unwrap()));

        self.index.append_value(index);
        self.id.append_value(item.id());
        self.time.append_value(item.start_time());
        self.spectrum_type.append_option(spectrum_type.as_ref());
        self.spectrum_representation
            .append_value(&mzdata::curie!(MS:1000128));

        // VENDORED PATCH (Draft 6): a range the source states wins over the computed one, and goes to
        // the columns only (the terms are masked out of `parameters` below).
        let stated = |acc: CURIE| {
            item.params().iter().find(|p| p.curie() == Some(acc)).and_then(|p| p.value.to_f64().ok())
        };
        self.lowest_observed_wavelength
            .append_value(stated(curie!(MS:1000619)).unwrap_or(summaries.mz_range.0));
        self.highest_observed_wavelength
            .append_value(stated(curie!(MS:1000618)).unwrap_or(summaries.mz_range.1));

        self.base_peak_mz.append_option(base_peak_mz);
        self.base_peak_intensity.append_option(base_peak_intensity);
        self.total_ion_current.append_value(tic);
        self.number_of_data_points.append_value(n_pts as u64);

        append_processing_reference(&mut self.data_processing_ref, item.params());

        if let Some(arrays) = auxiliary_arrays.as_ref() {
            let b = self.auxiliary_arrays.values();
            for a in arrays {
                b.append_value(a);
            }
            self.auxiliary_arrays.append(true);
        } else {
            self.auxiliary_arrays.append_null();
        }

        self.number_of_auxiliary_arrays
            .append_value(auxiliary_arrays.map(|v| v.len()).unwrap_or_default() as u32);

        for e in self.extra.iter_mut() {
            match e {
                SpectrumVisitor::Description(builder) => {
                    if builder.append_value(item.description()) {
                        self.curies_to_mask
                            .extend(builder.associated_curie_to_skip());
                    }
                }
            }
        }

        self.curies_to_mask
            .extend_from_slice(BUILTIN_SPECTRUM_PARAMS);
        // VENDORED PATCH (Draft 6): BUILTIN_SPECTRUM_PARAMS masks only the MS1/MSn types; mask
        // whatever type this wavelength spectrum carries in its column (e.g. MS:1000804).
        self.curies_to_mask.extend(spectrum_type);
        // The observed wavelength range has its own columns; keep the terms out of `parameters`.
        self.curies_to_mask.extend_from_slice(&[curie!(MS:1000619), curie!(MS:1000618)]);

        self.parameters
            .append_iter(item.params().iter().filter(|p| {
                if let Some(c) = p.curie() {
                    !self.curies_to_mask.contains(&c)
                } else {
                    p.name != crate::param::ENTITY_PROCESSING_PARAM
                }
            }));
        self.curies_to_mask.clear();
        true
    }
}

impl VisitorBase for WavelengthSpectrumDetailsBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        let mut fields = vec![
            field!("index", DataType::UInt64),
            field!("id", DataType::LargeUtf8),
            field!("time", DataType::Float64),
            field!("spectrum_type", self.spectrum_type.as_struct_type()),
            field!(
                "spectrum_representation",
                self.spectrum_representation.as_struct_type()
            ),
            field!("lowest_observed_wavelength", DataType::Float64),
            field!("highest_observed_wavelength", DataType::Float64),
            field!("number_of_data_points", DataType::UInt64),
            field!("lambda_max", DataType::Float64),
            field!("base_peak_intensity", DataType::Float32),
            field!("total_ion_current", DataType::Float32),
            field!("data_processing_id", DataType::LargeUtf8),
            field!(
                "parameters",
                DataType::LargeList(field!(
                    "item",
                    self.parameters.0.values_ref().as_struct_type()
                ))
            ),
            field!(
                "auxiliary_arrays",
                DataType::LargeList(field!(
                    "item",
                    self.auxiliary_arrays.values_ref().as_struct_type()
                ))
            ),
            field!("number_of_auxiliary_arrays", DataType::UInt32),
        ];

        for e in self.extra.iter() {
            fields.extend(e.fields());
        }
        fields
    }

    fn append_null(&mut self) {
        self.index.append_null();
        self.id.append_null();
        self.time.append_null();
        self.spectrum_type.append_null();
        self.spectrum_representation.append_null();
        self.lowest_observed_wavelength.append_null();
        self.highest_observed_wavelength.append_null();
        self.number_of_data_points.append_null();
        self.base_peak_mz.append_null();
        self.base_peak_intensity.append_null();
        self.total_ion_current.append_null();
        self.data_processing_ref.append_null();
        self.parameters.append_null();
        self.auxiliary_arrays.append_null();
        self.number_of_auxiliary_arrays.append_null();
        for e in self.extra.iter_mut() {
            e.append_null();
        }
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        let mut cols = Vec::new();
        let fields = self.fields();
        cols.extend([
            metacol!("spectrum type", [fields[3].name()], curie!(MS:1000559))
                .with_term_marker(true),
            metacol!(
                "spectrum representation",
                [fields[4].name()],
                curie!(MS:1000525)
            )
            .with_term_marker(true),
            metacol!(
                "lowest observed wavelength",
                [fields[5].name()],
                curie!(MS:1000619),
                Unit::Nanometer
            ),
            metacol!(
                "highest observed wavelength",
                [fields[6].name()],
                curie!(MS:1000618),
                Unit::Nanometer
            ),
            metacol!(
                "number of data points",
                [fields[7].name()],
                curie!(MS:1003060)
            ),
            metacol!(
                "lambda max",
                [fields[8].name()],
                curie!(MS:1003812),
                Unit::Nanometer
            ),
            metacol!(
                "base peak intensity",
                [fields[9].name()],
                curie!(MS:1000505),
                Unit::DetectorCounts
            ),
            metacol!(
                "total ion current",
                [fields[10].name()],
                curie!(MS:1000285),
                Unit::DetectorCounts
            ),
        ]);

        for e in self.extra.iter() {
            cols.extend(e.map_metadata_columns());
        }
        cols
    }
}

impl ArrayBuilder for WavelengthSpectrumDetailsBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.index.len()
    }

    fn finish(&mut self) -> ArrayRef {
        let schema = self.fields();

        let mut arrays: Vec<ArrayRef> = vec![
            finish_it!(self.index),
            finish_it!(self.id),
            finish_it!(self.time),
            self.spectrum_type.finish(),
            self.spectrum_representation.finish(),
            finish_it!(self.lowest_observed_wavelength),
            finish_it!(self.highest_observed_wavelength),
            finish_it!(self.number_of_data_points),
            finish_it!(self.base_peak_mz),
            finish_it!(self.base_peak_intensity),
            finish_it!(self.total_ion_current),
            finish_it!(self.data_processing_ref),
            self.parameters.finish(),
            finish_it!(self.auxiliary_arrays),
            finish_it!(self.number_of_auxiliary_arrays),
        ];

        finish_extra!(self, arrays);

        Arc::new(StructArray::new(schema.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let schema = self.fields();

        let mut arrays: Vec<ArrayRef> = vec![
            finish_cloned!(self.index),
            finish_cloned!(self.id),
            finish_cloned!(self.time),
            self.spectrum_type.finish_cloned(),
            self.spectrum_representation.finish_cloned(),
            finish_cloned!(self.lowest_observed_wavelength),
            finish_cloned!(self.highest_observed_wavelength),
            finish_cloned!(self.number_of_data_points),
            finish_cloned!(self.base_peak_mz),
            finish_cloned!(self.base_peak_intensity),
            finish_cloned!(self.total_ion_current),
            finish_cloned!(self.data_processing_ref),
            self.parameters.finish_cloned(),
            finish_cloned!(self.auxiliary_arrays),
            finish_cloned!(self.number_of_auxiliary_arrays),
        ];

        finish_cloned_extra!(self, arrays);

        Arc::new(StructArray::new(schema.into(), arrays, None))
    }
}

#[derive(Debug)]
pub struct WavelengthSpectrumBuilder {
    spectrum_index_counter: u64,
    scan_index_counter: u64,
    pub(crate) spectrum: WavelengthSpectrumDetailsBuilder,
    pub(crate) scan: ScanBuilder,
    id_to_index: HashMap<String, u64>,
}

impl Default for WavelengthSpectrumBuilder {
    fn default() -> Self {
        Self {
            spectrum_index_counter: 0,
            scan_index_counter: 0,
            spectrum: Default::default(),
            scan: ScanBuilder::for_wavelength_spectra(),
            id_to_index: Default::default(),
        }
    }
}

impl WavelengthSpectrumBuilder {
    pub fn spectrum_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.spectrum.map_metadata_columns()
    }

    pub fn scan_metadata_columns(&self) -> Vec<MetadataColumn> {
        self.scan.map_metadata_columns()
    }

    /// Calls [`ArrayBuilder::finish`] on the spectrum facet, consuming the
    /// accumulated arrays to build the table as a [`StructArray`].
    pub fn finish_spectrum(&mut self) -> ArrayRef {
        self.spectrum.finish()
    }

    /// Calls [`ArrayBuilder::finish`] on the scan facet, consuming the
    /// accumulated arrays to build the table as a [`StructArray`].
    pub fn finish_scan(&mut self) -> ArrayRef {
        self.scan.finish()
    }

    pub fn add_visitors_from(&mut self, visitors: SpectrumFieldVisitors) {
        self.spectrum.extend_extra_fields(visitors.spectrum_fields);
        self.scan.extend_extra_fields(visitors.spectrum_scan_fields);
    }

    pub fn append_value<
        C: CentroidLike,
        D: DeconvolutedCentroidLike,
        S: SpectrumLike<C, D> + 'static,
    >(
        &mut self,
        item: &S,
        auxiliary_arrays: Option<Vec<AuxiliaryArray>>,
    ) -> bool {
        self.id_to_index
            .insert(item.id().to_string(), self.spectrum_index_counter);
        let out = self
            .spectrum
            .append_value(self.spectrum_index_counter, item, auxiliary_arrays);
        for s in item.acquisition().scans.iter() {
            self.scan
                .append_value(&(self.spectrum_index_counter, self.scan_index_counter, s));
            self.scan_index_counter += 1;
        }
        self.spectrum_index_counter += 1;
        out
    }

    pub fn add_spectrum_param_field<T: StructVisitorBuilder<SpectrumDescription>>(
        &mut self,
        visitor: T,
    ) {
        self.spectrum
            .extra
            .push(SpectrumVisitor::Description(Box::new(visitor)));
    }

    pub fn add_scan_field(
        &mut self,
        visitor: impl StructVisitorBuilder<mzdata::spectrum::ScanEvent>,
    ) {
        self.scan.extra.push(Box::new(visitor));
    }

    pub fn index_counter(&self) -> u64 {
        self.spectrum_index_counter
    }

    fn check_lengths_equal(&self) -> bool {
        let n = self.spectrum.len().max(self.scan.len());
        self.spectrum.len() == n && self.scan.len() == n
    }

    pub fn equalize_lengths(&mut self) {
        let n = self.spectrum.len().max(self.scan.len());

        while n > self.spectrum.len() {
            self.spectrum.append_null();
        }

        while n > self.scan.len() {
            self.scan.append_null();
        }
    }

    pub fn spectrum(&self) -> &WavelengthSpectrumDetailsBuilder {
        &self.spectrum
    }

    pub fn scan(&self) -> &ScanBuilder {
        &self.scan
    }

    /// Get a mutable reference to the builder of the `spectrum` facet, the primary metadata facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn spectrum_mut(&mut self) -> &mut WavelengthSpectrumDetailsBuilder {
        &mut self.spectrum
    }

    /// Get a mutable reference to the builder of the `scan` facet.
    ///
    /// Care **must** be taken not to call the [`ArrayBuilder::finish`] method
    /// while other facets are still being built.
    pub fn scan_mut(&mut self) -> &mut ScanBuilder {
        &mut self.scan
    }
}

impl VisitorBase for WavelengthSpectrumBuilder {
    fn fields(&self) -> Vec<FieldRef> {
        vec![
            field!(SPECTRUM, self.spectrum.as_struct_type()),
            field!(SCAN, self.scan.as_struct_type()),
        ]
    }

    fn append_null(&mut self) {
        self.spectrum.append_null();
        self.scan.append_null();
    }

    fn map_metadata_columns(&self) -> Vec<MetadataColumn> {
        Vec::new()
    }
}

impl ArrayBuilder for WavelengthSpectrumBuilder {
    anyways!();

    fn len(&self) -> usize {
        self.spectrum.len()
    }

    fn finish(&mut self) -> ArrayRef {
        self.equalize_lengths();

        let fields = self.fields();
        let arrays = vec![self.spectrum.finish(), self.scan.finish()];

        Arc::new(StructArray::new(fields.into(), arrays, None))
    }

    fn finish_cloned(&self) -> ArrayRef {
        let fields = self.fields();
        assert!(
            self.check_lengths_equal(),
            "Verify all facets are of equal length, call `equalize_lengths` first!"
        );
        let arrays = vec![self.spectrum.finish_cloned(), self.scan.finish_cloned()];
        Arc::new(StructArray::new(fields.into(), arrays, None))
    }
}

#[cfg(test)]
mod test {
    use crate::constants::SPECTRUM;

    use super::*;
    use arrow::{
        array::{Array, AsArray},
        datatypes::{Float32Type, Float64Type},
    };
    use mzdata::{self, meta::DissociationMethodTerm, spectrum::DataArray};
    use std::io;

    #[test]
    fn test_auxiliary_array_visitor() {
        let mut dat = DataArray::from_name_type_size(
            &mzdata::spectrum::ArrayType::BaselineArray,
            mzdata::spectrum::BinaryDataArrayType::Float32,
            20,
        );
        for _ in 0..10 {
            dat.push(10.0f32).unwrap();
        }
        let aux = AuxiliaryArray::from_data_array(&dat).unwrap();
        let mut builder = AuxiliaryArrayBuilder::default();
        builder.append_value(&aux);
        let arrays = builder.finish();
        let arrays = arrays.as_struct();
        assert_eq!(arrays.len(), 1);
        let name = arrays.column_by_name("name").unwrap();
        let name = name.as_struct();
        let name = name
            .column_by_name("name")
            .unwrap()
            .as_string::<i64>()
            .value(0);
        assert_eq!("baseline array", name);

        let reader = crate::reader::visitor::AuxiliaryArrayVisitor::default();
        let rebuilt = reader.visit(arrays);
        let dup = &rebuilt[0];
        assert_eq!(dup.dtype(), dat.dtype());
        assert_eq!(dup.name(), dat.name());
        assert_eq!(dup.raw_len(), dat.raw_len());
    }

    #[test]
    fn test_custom_param_builder() {
        let mut builder = CustomBuilderFromParameter::from_spec(
            mzdata::curie!(MS:999999),
            "testfoo",
            DataType::Float64,
        );
        builder.append_null();
        builder.append_value(&vec![
            mzdata::Param::builder()
                .curie(mzdata::curie!(MS:999999))
                .name("testfoo")
                .value(100.0)
                .build(),
        ]);
        builder.finish();
        let mut builder = CustomBuilderFromParameter::from_spec(
            mzdata::curie!(MS:999999),
            "testfoo",
            DataType::LargeUtf8,
        );
        builder.append_null();
        builder.append_value(&vec![
            mzdata::Param::builder()
                .curie(mzdata::curie!(MS:999999))
                .name("testfoo")
                .value("bar")
                .build(),
        ]);
        builder.finish();
        let mut builder = CustomBuilderFromParameter::from_spec(
            mzdata::curie!(MS:999999),
            "testfoo",
            DataType::Boolean,
        );
        builder.append_null();
        builder.append_value(&vec![
            mzdata::Param::builder()
                .curie(mzdata::curie!(MS:999999))
                .name("testfoo")
                .value(true)
                .build(),
        ]);
        builder.finish();
    }

    #[test_log::test]
    fn test_build_derived() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let spec = reader.get_spectrum_by_index(2).unwrap();
        let activation = spec.precursor().unwrap().activation();
        let mut builder = ActivationBuilder::default();
        builder.append_value(activation);
        let dm_visitor = &builder.dissociation_method;
        assert_eq!(dm_visitor.len(), 1);
        let dat = builder.finish();
        let dat = dat.as_struct();
        let ce_col = dat.column(1).as_primitive::<Float32Type>();
        assert_eq!(ce_col.value(0), activation.energy);
        let dm_col = dat.column(0).as_string::<i32>();
        let dm_curie_str = dm_col.value(0);
        let dm_curie = dm_curie_str.parse::<CURIE>().unwrap();
        let dm = DissociationMethodTerm::from_curie(&dm_curie).unwrap();
        assert_eq!(dm, *activation.method().unwrap());
        Ok(())
    }

    #[test]
    fn unpromoted_list_parameters_store_literal_json() {
        use mzdata::params::Value;

        let list = Value::List(vec![
            Value::Int(-2),
            Value::String("quoted \"value\"".into()),
            Value::List(vec![Value::Boolean(true), Value::Empty, Value::Float(f64::INFINITY)].into()),
            Value::Buffer(vec![0, 255].into()),
        ].into());
        let mut builder = super::ParamValueBuilder::default();
        super::StructVisitor::append_value(&mut builder, &list);
        super::StructVisitor::append_value(&mut builder, &Value::List(Vec::new().into()));
        let values = builder.string.finish();
        assert_eq!(serde_json::from_str::<serde_json::Value>(values.value(0)).unwrap(),
                   serde_json::json!([-2, "quoted \"value\"", [true, null, "inf"], [0, 255]]));
        assert_eq!(values.value(1), "[]");
    }

    #[test]
    fn test_build_spectra() -> io::Result<()> {
        let mut reader = mzdata::MZReader::open_path("small.mzML")?;
        let spec = reader.get_spectrum_by_index(2).unwrap();

        let mut builder = SpectrumBuilder::default();

        builder.add_spectrum_param_field(
            CustomBuilderFromParameter::from_spec(
                mzdata::curie!(MS:1000504),
                "base peak m/z",
                DataType::Float64,
            )
            .with_name("base_peak_mz_3")
            .with_unit_fixed(Unit::MZ.to_curie()),
        );
        builder.add_spectrum_param_field(
            CustomBuilderFromParameter::from_spec(
                mzdata::curie!(MS:1000504),
                "base peak m/z",
                DataType::Float64,
            )
            .with_unit_field()
            .with_name("base_peak_mz_2"),
        );

        let meta_map = builder.spectrum.map_metadata_columns();
        assert!(
            meta_map
                .iter()
                .find(|v| v.name == "base_peak_mz_2")
                .is_some()
        );
        // Match the main column plus the two addons, but not the unit column
        assert_eq!(
            meta_map
                .iter()
                .filter(|v| v.accession == Some(curie!(MS:1000504)))
                .count(),
            3
        );

        builder.append_value(&spec, Default::default());
        builder.equalize_lengths();
        builder.append_null();
        let arrays = builder.finish_cloned();
        let arrays = arrays.as_struct();
        let arrays = arrays.column_by_name(SPECTRUM).unwrap();
        let arrays = arrays.as_struct();

        let names = arrays.column_names();

        assert!(names.contains(&"base_peak_mz_2"));
        assert!(names.contains(&"base_peak_mz_2_unit"));
        assert!(names.contains(&"base_peak_mz_3"));

        let arr1 = arrays.column_by_name("base_peak_mz").unwrap();
        let arr2 = arrays.column_by_name("base_peak_mz_3").unwrap();
        let arr1 = arr1.as_primitive::<Float64Type>();
        let arr2 = arr2.as_primitive::<Float64Type>();

        let x1 = arr1.value(0);
        let x2 = arr2.value(0);
        let e = (x1 - x2).abs();

        // They are not identical because the former is computed from the data while the latter
        // is read as a cvParam from the input.
        assert!(e < 1e-5, "{x1} - {x2} = {e} > 1e-5");

        let arr3 = arrays.column_by_name("base_peak_mz_2_unit").unwrap();
        assert_eq!(arr3.len(), 2);

        Ok(())
    }

    /// Build a spectrum whose raw arrays are an INTEGER axis + intensity and carry NO `m/z array` —
    /// exactly what the grid / ims-compact lanes hand the writer.
    #[cfg(test)]
    fn mz_less_spectrum(
        n: usize,
    ) -> mzdata::spectrum::MultiLayerSpectrum<mzpeaks::CentroidPeak, mzpeaks::DeconvolutedPeak> {
        use mzdata::spectrum::bindata::{BinaryDataArrayType, DataArray};
        let mut arrays = mzdata::spectrum::BinaryArrayMap::new();
        let tofs: Vec<i32> = (0..n as i32).collect();
        let intens: Vec<f32> = vec![1.0; n];
        let mut tof = DataArray::wrap(
            &mzdata::spectrum::ArrayType::nonstandard("tof_index"),
            BinaryDataArrayType::Int32,
            Vec::new(),
        );
        tof.update_buffer(tofs.as_slice()).unwrap();
        arrays.add(tof);
        let mut it = DataArray::wrap(
            &mzdata::spectrum::ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
            Vec::new(),
        );
        it.update_buffer(intens.as_slice()).unwrap();
        arrays.add(it);
        mzdata::spectrum::MultiLayerSpectrum::new(
            SpectrumDescription::default(),
            Some(arrays),
            None,
            None,
        )
    }

    fn summary_param(name: &str, c: CURIE, v: f64) -> mzdata::params::Param {
        mzdata::params::Param::builder()
            .name(name)
            .curie(c)
            .value(v)
            .build()
    }

    /// REGRESSION. A spectrum whose raw arrays hold an integer axis instead of `m/z array` yields no
    /// data-derived summary at all (mzdata's `fetch_summaries` bails when `mzs()` errors), so the
    /// writer used to ship `total_ion_current = 0` with a null base peak on every gridded spectrum.
    /// When the derived summary is empty, the explicit MS:1000285 / MS:1000504 / MS:1000505 params
    /// on the description must win — the same fallback the observed-m/z range already had.
    #[test]
    fn mz_less_arrays_fall_back_to_explicit_summary_params() {
        use arrow::array::ArrayBuilder;
        use arrow::datatypes::Float32Type;

        let mut spec = mz_less_spectrum(60);
        let d = spec.description_mut();
        d.add_param(summary_param("total ion current", curie!(MS:1000285), 6800.0));
        d.add_param(summary_param("base peak m/z", curie!(MS:1000504), 500.5));
        d.add_param(summary_param("base peak intensity", curie!(MS:1000505), 900.0));
        d.add_param(summary_param("lowest observed m/z", curie!(MS:1000528), 100.25));
        d.add_param(summary_param("highest observed m/z", curie!(MS:1000527), 900.75));

        let mut builder = SpectrumDetailsBuilder::default();
        builder.append_value::<mzpeaks::CentroidPeak, mzpeaks::DeconvolutedPeak, _>(
            0,
            &spec,
            EntryMetadataDerivedFromData::default(),
        );
        let arrays = builder.finish();
        let arrays = arrays.as_struct();

        let tic = arrays
            .column_by_name("total_ion_current")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert!(!tic.is_null(0), "TIC must not be null");
        assert_eq!(tic.value(0), 6800.0, "TIC must come from MS:1000285");

        let bpmz = arrays
            .column_by_name("base_peak_mz")
            .unwrap()
            .as_primitive::<Float64Type>();
        assert!(!bpmz.is_null(0), "base peak m/z must not be null");
        assert_eq!(bpmz.value(0), 500.5);
        let bpint = arrays
            .column_by_name("base_peak_intensity")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert_eq!(bpint.value(0), 900.0);

        let lo = arrays
            .column_by_name("lowest_observed_mz")
            .unwrap()
            .as_primitive::<Float64Type>();
        let hi = arrays
            .column_by_name("highest_observed_mz")
            .unwrap()
            .as_primitive::<Float64Type>();
        assert_eq!(lo.value(0), 100.25);
        assert_eq!(hi.value(0), 900.75);
    }

    /// REGRESSION for the dual-facet shape that ships in the published Shimadzu archives: a `.lcd`
    /// scan holding BOTH a profile trace and a centroid list keeps its `PeakSet` through the grid
    /// route, so the raw arrays are m/z-less while `peaks()` still yields a summary. The fallback
    /// must fire anyway — gated on "the arrays carry signal on a non-m/z axis", not on "nothing
    /// anywhere produced a summary" — and the TIC must come from MS:1000285 (the stored profile
    /// span), not from the centroid list riding alongside it.
    #[test]
    fn mz_less_arrays_with_a_peak_set_still_use_the_explicit_params() {
        use arrow::array::ArrayBuilder;
        use arrow::datatypes::Float32Type;

        let mut spec = mz_less_spectrum(128);
        spec.peaks = Some(mzpeaks::PeakSet::new(vec![
            mzpeaks::CentroidPeak::new(300.0, 111.0, 0),
            mzpeaks::CentroidPeak::new(456.0, 222.0, 1),
        ]));
        let d = spec.description_mut();
        d.add_param(summary_param("total ion current", curie!(MS:1000285), 13220.0));
        d.add_param(summary_param("base peak m/z", curie!(MS:1000504), 500.5));
        d.add_param(summary_param("base peak intensity", curie!(MS:1000505), 900.0));

        let mut builder = SpectrumDetailsBuilder::default();
        builder.append_value::<mzpeaks::CentroidPeak, mzpeaks::DeconvolutedPeak, _>(
            0,
            &spec,
            EntryMetadataDerivedFromData::new(None, None, Some(128), Some(2)),
        );
        let arrays = builder.finish();
        let arrays = arrays.as_struct();

        let tic = arrays
            .column_by_name("total_ion_current")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert_eq!(
            tic.value(0),
            13220.0,
            "an attached peak set must not suppress the MS:1000285 fallback"
        );
        let bpmz = arrays
            .column_by_name("base_peak_mz")
            .unwrap()
            .as_primitive::<Float64Type>();
        assert_eq!(
            bpmz.value(0),
            500.5,
            "base peak must come from MS:1000504, not from the centroid list"
        );
        let bpint = arrays
            .column_by_name("base_peak_intensity")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert_eq!(bpint.value(0), 900.0);
    }

    /// The fallback must NOT invent data. A genuinely empty spectrum has an empty intensity array,
    /// so the gate is false even though its source header may state a TIC and a base peak (mzML
    /// `defaultArrayLength="0"` scans do exactly that): its bounds stay NULL, it gains no base peak,
    /// and its TIC stays 0 — the truth for a spectrum with nothing in it.
    #[test]
    fn empty_spectrum_keeps_null_bounds_and_no_base_peak() {
        use arrow::array::ArrayBuilder;
        use arrow::datatypes::Float32Type;

        let mut spec = mz_less_spectrum(0);
        let d = spec.description_mut();
        d.add_param(summary_param("total ion current", curie!(MS:1000285), 1104.94));
        d.add_param(summary_param("base peak m/z", curie!(MS:1000504), 268.833));
        d.add_param(summary_param("base peak intensity", curie!(MS:1000505), 197.18));
        let spec = spec;
        let mut builder = SpectrumDetailsBuilder::default();
        builder.append_value::<mzpeaks::CentroidPeak, mzpeaks::DeconvolutedPeak, _>(
            0,
            &spec,
            EntryMetadataDerivedFromData::default(),
        );
        let arrays = builder.finish();
        let arrays = arrays.as_struct();

        for col in ["lowest_observed_mz", "highest_observed_mz", "base_peak_mz"] {
            let a = arrays
                .column_by_name(col)
                .unwrap()
                .as_primitive::<Float64Type>();
            assert!(a.is_null(0), "{col} must stay NULL on an empty spectrum");
        }
        let bpint = arrays
            .column_by_name("base_peak_intensity")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert!(bpint.is_null(0), "base_peak_intensity must stay NULL");
        let tic = arrays
            .column_by_name("total_ion_current")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert_eq!(tic.value(0), 0.0, "an empty spectrum's TIC is legitimately 0");
    }

    /// The fallback must not disturb the ordinary path: when the raw arrays DO carry m/z, the
    /// data-derived summary wins even if the description states something else.
    #[test]
    fn data_derived_summary_wins_when_mz_array_is_present() {
        use arrow::array::ArrayBuilder;
        use arrow::datatypes::Float32Type;
        use mzdata::spectrum::bindata::{BinaryDataArrayType, DataArray};

        let mut arrays_map = mzdata::spectrum::BinaryArrayMap::new();
        let mzs: Vec<f64> = vec![100.0, 200.0, 300.0];
        let intens: Vec<f32> = vec![1.0, 7.0, 2.0];
        let mut mz = DataArray::wrap(
            &mzdata::spectrum::ArrayType::MZArray,
            BinaryDataArrayType::Float64,
            Vec::new(),
        );
        mz.update_buffer(mzs.as_slice()).unwrap();
        arrays_map.add(mz);
        let mut it = DataArray::wrap(
            &mzdata::spectrum::ArrayType::IntensityArray,
            BinaryDataArrayType::Float32,
            Vec::new(),
        );
        it.update_buffer(intens.as_slice()).unwrap();
        arrays_map.add(it);
        let mut descr = SpectrumDescription::default();
        // Deliberately wrong explicit params: they must be ignored here.
        descr.add_param(summary_param("total ion current", curie!(MS:1000285), 99999.0));
        descr.add_param(summary_param("base peak m/z", curie!(MS:1000504), 4242.0));
        descr.add_param(summary_param("base peak intensity", curie!(MS:1000505), 4242.0));
        let spec: mzdata::spectrum::MultiLayerSpectrum<
            mzpeaks::CentroidPeak,
            mzpeaks::DeconvolutedPeak,
        > = mzdata::spectrum::MultiLayerSpectrum::new(descr, Some(arrays_map), None, None);

        let mut builder = SpectrumDetailsBuilder::default();
        builder.append_value::<mzpeaks::CentroidPeak, mzpeaks::DeconvolutedPeak, _>(
            0,
            &spec,
            EntryMetadataDerivedFromData::default(),
        );
        let arrays = builder.finish();
        let arrays = arrays.as_struct();
        let tic = arrays
            .column_by_name("total_ion_current")
            .unwrap()
            .as_primitive::<Float32Type>();
        assert_eq!(tic.value(0), 10.0, "TIC must stay data-derived");
        let bpmz = arrays
            .column_by_name("base_peak_mz")
            .unwrap()
            .as_primitive::<Float64Type>();
        assert_eq!(bpmz.value(0), 200.0, "base peak m/z must stay data-derived");
    }
}
