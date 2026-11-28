"""Independently construct, rewrite and export REQUIRED Arrow UTF8 processing identifiers."""
import argparse
from io import BytesIO
from pathlib import Path
from subprocess import run
from xml.etree import ElementTree as ET
import hashlib
import json
import zipfile

import pyarrow as pa
import pyarrow.parquet as pq

parser = argparse.ArgumentParser(description=__doc__)
for option in ('binary','fixture','artifacts'):
    parser.add_argument('--'+option, type=Path, required=True)
parser.add_argument('--expect-redundant', action='store_true')
args = parser.parse_args()
args.artifacts.mkdir(parents=True, exist_ok=True)

def sha(path):
    with path.open('rb') as handle:
        return hashlib.file_digest(handle,'sha256').hexdigest()

def convert(src, out, *extra):
    proc = run([args.binary, src, '-o', out, '--force', *extra], capture_output=True, check=True)
    out.with_suffix(out.suffix+'.log').write_bytes(proc.stdout + proc.stderr)

table = 'chromatograms_metadata.parquet'
column = 'data_processing_id'
base = args.artifacts / 'seed.mzpeak'
convert(args.fixture, base, "--no-chromatograms")
cases = []
for kind, dtype in [('utf8-view', pa.string_view()), ('dictionary-utf8', pa.dictionary(pa.int32(), pa.string()))]:
    directory = args.artifacts / kind
    directory.mkdir(exist_ok=True)
    legacy = directory / 'required.mzpeak'
    rewritten = directory / 'rewrite.mzpeak'
    xml = directory / 'rewrite.mzML'
    with zipfile.ZipFile(base) as archive:
        index = json.loads(archive.read('mzpeak_index.json'))
        default = index['metadata']['run']['default_data_processing_id']
        override = next(p['id'] for p in index['metadata']['data_processing_method_list'] if p['id'] != default)
        entry = next(f for f in index['files'] if f['name'] == table)
        frame = pq.read_table(BytesIO(archive.read(table)))
        native_ids = frame['id'].to_pylist()
        assert native_ids == ['tic', 'sic']
        values = pa.array([default, override], type=dtype)
        field = pa.field(column, dtype, nullable=False, metadata={b'input-field-metadata': b'retained'})
        frame = frame.set_column(frame.schema.get_field_index(column), field, values)
        payload = BytesIO()
        pq.write_table(frame, payload, write_page_index=True)
        raw = payload.getvalue()
        entry['checksum'] = hashlib.sha512(raw).hexdigest()
        with zipfile.ZipFile(legacy, 'w') as fixture:
            for member in archive.namelist():
                fixture.writestr(member, raw if member == table else
                                 json.dumps(index).encode() if member == 'mzpeak_index.json' else
                                 archive.read(member))
    convert(legacy, rewritten)
    with zipfile.ZipFile(rewritten) as archive:
        frame = pq.read_table(BytesIO(archive.read(table)))
        field = frame.schema.field(column)
        assert field.type == dtype and field.metadata == {b'input-field-metadata': b'retained'}
        row_values = frame[column].to_pylist()
    assert frame['id'].to_pylist() == native_ids
    convert(rewritten, xml)
    owner = ET.parse(xml).find(".//{*}chromatogram[@id='sic']").get('dataProcessingRef')
    expected = [default, override] if args.expect_redundant else [None, override]
    assert row_values == expected and field.nullable != args.expect_redundant
    if not args.expect_redundant:
        assert owner == override
    cases.append(dict(kind=kind, input_sha256=sha(legacy), rewrite_sha256=sha(rewritten),
                      mzml_sha256=sha(xml), run_default=default, distinct_override=override,
                      arrow_type=str(field.type), nullable=field.nullable, row_values=row_values,
                      field_metadata=field.metadata[b'input-field-metadata'].decode(),
                      exported_distinct_override=owner))
result = dict(binary_sha256=sha(args.binary), fixture_sha256=sha(args.fixture),
              seed_sha256=sha(base), pyarrow=str(pa.__version__),
              expects_redundant=args.expect_redundant, cases=cases)
(args.artifacts/'result.json').write_text(json.dumps(result,indent=2)+'\n')
print(json.dumps(result,indent=2))
