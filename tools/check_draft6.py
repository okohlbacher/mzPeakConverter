#!/usr/bin/env python3
"""Independent mzPeak conformance gate against a pinned, local spec checkout.

Usage:  check_draft6.py --spec SPEC_DIR [--json FILE] [--obo PATH]...
                        [--deep-signal [--deep-max-chunks N]] ARCHIVE...

ARCHIVE is a packed ZIP (.mzpeak) or an unpacked directory. Exit 0 when every
archive passes, 1 when any has errors, 2 on usage/spec problems, 3 when none has
errors but the deep signal audit left chunks unchecked (INCOMPLETE, not PASS).
The JSON report lists, per archive, errors, warnings and counts.

Every check cites the pinned spec text it rests on (SPEC_DIR/docs, SPEC_DIR/schema).
Only MUST-level statements produce errors; SHOULD-level ones produce warnings.

Checked
  spec      every "$ref" in SPEC_DIR/schema/*.json resolves offline against the
            local files (remote main-branch URLs are mapped to the local copy;
            nothing is fetched).
  zip       members STORED (container.md), no ZIP encryption, UTF-8 flag on
            non-ASCII names, local header sane; duplicates -> warning (last wins).
  index     mzpeak_index.json at root, UTF-8, valid against schema/mzpeak_index.json;
            listed members present, names relative (no '..', no absolute path);
            SHA-512 of the raw member bytes equals `checksum` (conformance.md);
            unlisted members -> warning (index-file.md says MUST list,
            conformance.md says extra members MUST NOT cause rejection).
            x-key-space ids unique, x-references resolve (index-file.md).
            Every CURIE prefix in the index and array indices is in cv_list. Used
            vocabularies identify a version without an explicitly floating branch or placeholder.
            column_mapping time units are UO:0000031; mapping paths resolve (warn).
            Declared imaging profile: committed IMS URI, one grid with two positive pixel counts,
            physical units and mapped integer XY/Z positions. At least one scan has paired XY.
  parquet   (known Parquet data kinds only) PAR1 file; for every column chunk of
            every non-empty row group: column index, offset index, statistics
            (parquet.md "Index levels", conformance.md).
  metadata  first column `index`: non-null, starts at 0 (spectrum only, spectra.md),
            +1 per row; other facets: first column `source_index` non-null and
            resolving to the entity's index; spectrum `precursor_index`,
            `data_processing_id`, `instrument_configuration_id` FKs when present.
  signal    <entity>_array_index KV present and schema-valid; prefix point|chunk;
            every entry path resolves under the prefix; <entity>_index entry is
            the first child, uint64, MS:1003870/MS:1000522; optional time index
            float64 in UO:0000031; one layout family; chunk_start/end/encoding/
            values exactly once; entity index ascending and resolving to metadata;
            point layout: sorting ranks >=1 lexicographically ascending within an
            entity (nulls skipped, null marking); chunk layout: chunk_start <=
            chunk_end, chunks ascending and non-overlapping; per-entity point
            counts equal number_of_data_points (data_arrays) / number_of_peaks
            (peaks) — point layout, and chunk layout via an untransformed
            chunk_secondary list column.

Optional --deep-signal decodes every chunk row of chunk-layout signal files:
  main axis per chunk_encoding — MS:1000576 values + excluded start, MS:1003089
            deltas (null-aware, the spec's null_delta_decode), MS:1002312 Numpress
            linear bytes (start included; needs pynumpress, else UNCHECKED),
            MS:1003826 grid (first index absolute, then deltas; MS:1003824
            (a+b i)/s and MS:1003825 (a+b i)^2/s decoded; MS:1004031 and
            MS:1004030 checked against their calibrated endpoints; other models: length
            only); f32 or f64.
  bounds    decoded values within [chunk_start, chunk_end], nondecreasing, first
            == chunk_start, last == chunk_end (exact for basic; rounding bound for
            delta; one fixed-point quantum for Numpress; one grid step or 1e-6
            relative for grids); no run of >= 3 nulls.
  parallel  every chunk_secondary / non-main chunk_transform column, grouped by
            array identity (array_type, array_name, data_type, unit,
            data_processing_id), decodes to the main-axis length in each chunk
            (SLOF by byte count, PIC/linear secondary via pynumpress, grid by
            index count); null or empty = absent placeholder; an array absent in
            some chunks of an entity and present in others is an error;
            alternatives of one array must agree. number_of_data_points/_peaks are
            then compared with the decoded main-axis totals.
  prefixes  chunk_encoding and grid_type CURIE prefixes must be in cv_list.
Unknown encodings, transforms or grid models are not errors (conformance.md:
ignore unrecognized CV terms) but are counted as deep_unchecked:<reason>, as are
rows beyond --deep-max-chunks; any unchecked chunk makes the archive INCOMPLETE.

Optional --obo checks mandatory file-level CV mappings and the ancestry of array-index data_type, array_type and unit
terms using local ontology snapshots. Without --obo, no ontology is loaded.

Not checked: table CV-mapping rules and optional file CV-mapping rules,
chunk value decoding and parallel lengths inside chunks unless --deep-signal,
null-pair geometry beyond the >= 3 run rule, auxiliary arrays, provenance signatures, encryption,
length-unit ancestry without its OBO, CURIEs inside arbitrary Parquet values.

Large files: ZIP members are mmapped and handed to pyarrow as zero-copy
BufferReader slices; table scans read only the needed columns in bounded batches.
"""
import argparse
import hashlib
import json
import mmap
import os
import re
import struct
import sys
import zipfile
from collections import Counter, defaultdict
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq
from jsonschema import Draft7Validator
from referencing import Registry, Resource
from referencing.exceptions import Unresolvable

REMOTE = "https://raw.githubusercontent.com/HUPO-PSI/mzPeak-specification/refs/heads/main/schema/"
PARQUET_KINDS = {"data_arrays", "peaks", "metadata", "scans", "precursors",
                 "selected_ions", "products", "signature"}
SIGNAL_KINDS = {"data_arrays", "peaks"}
CURIE = re.compile(r"^([A-Za-z][A-Za-z0-9_.-]*):\S+$")
CURIE_KEYS = {"accession", "unit", "data_type", "array_type", "transform"}
BATCH = 1 << 16
DEEP_BATCH = 1 << 10  # chunk rows per deep-audit batch: each row is a whole list of points
MAX_MSGS = 20  # per error code; the count is always complete


SIGNAL_TERM_ROOTS = {
    "data_type": "MS:1000518",   # binary data type
    "array_type": "MS:1000513",  # binary data array
    "unit": "UO:0000000",       # includes PSI-MS unit terms linked to the UO root
}


class SignalOntology:
    """The is_a graph of the supplied OBO term stanzas."""

    def __init__(self, paths):
        self.parents = defaultdict(set)
        self.aliases = {}
        self.obsolete = set()
        self.prefixes = set()
        self.ancestors = {}
        for path in paths:
            inside_term = False
            tags = defaultdict(list)
            with Path(path).open(encoding="utf-8-sig") as source:
                for line in source:
                    line = line.strip()
                    if line.startswith("[") and line.endswith("]"):
                        self._record(tags)
                        tags.clear()
                        inside_term = line == "[Term]"
                    elif inside_term:
                        tag, _, value = line.partition(":")
                        if tag in {"id", "alt_id", "is_a", "is_obsolete"} and value.strip():
                            # CURIEs and booleans are one token; comments and qualifiers may follow.
                            token = value.strip().split(maxsplit=1)[0]
                            tags[tag].append(token)
            self._record(tags)

    def _record(self, tags):
        if not tags.get("id"):
            return
        term = tags["id"][0]
        self.parents[term].update(tags["is_a"])
        self.prefixes.add(term.split(":", 1)[0])
        self.aliases.update((alias, term) for alias in tags["alt_id"])
        if "true" in tags["is_obsolete"]:
            self.obsolete.add(term)

    def is_descendant(self, term, root):
        if term not in self.ancestors:
            seen = set()
            pending = list(self.parents[term])
            while pending:
                parent = pending.pop()
                parent = self.aliases.get(parent, parent)
                if parent not in seen:
                    seen.add(parent)
                    pending.extend(self.parents.get(parent, ()))
            self.ancestors[term] = seen
        return root in self.ancestors[term]

    def check_entry(self, entry, member, rep):
        for field, root in SIGNAL_TERM_ROOTS.items():
            value = entry.get(field)
            if not value:
                continue
            term = self.aliases.get(value, value)
            prefix = term.split(":", 1)[0]
            detail = f"{entry['path']} {field}={value}"
            if prefix not in self.prefixes:
                rep.error("cv_ontology_missing", member, f"{detail}: no ontology supplied for {prefix}")
            elif term not in self.parents:
                rep.error("cv_term_unknown", member, f"{detail}: absent from supplied ontology")
            elif term in self.obsolete:
                rep.error("cv_term_obsolete", member, f"{detail}: obsolete term ({term})")
            elif not ((field == "unit" and term == root) or self.is_descendant(term, root)):
                rep.error("cv_term_ancestry", member, f"{detail}: expected a descendant of {root}")

    def check_file_rules(self, index, rules, rep):
        """Apply each mandatory pinned file mapping independently to its actual JSON records."""
        for rule in rules:
            if rule["requirement_level"] != "MUST":
                continue
            scope = rule["scope_path"]
            param_path = rule["cv_element_path"].removeprefix(scope).strip("/").split("/")
            for item, path in _mapping_values(index, scope.strip("/").split("/")):
                accessions = [self.aliases.get(v, v) for v, _ in _mapping_values(item, param_path)
                              if isinstance(v, str)]
                result = []
                rule_id = rule["id"]
                rep.counts[f"file_rule:{rule_id}"] += 1
                for term in rule["cv_terms"]:
                    root = term["term_accession"]
                    if root not in self.parents:
                        rep.error("cv_ontology_missing", "mzpeak_index.json",
                                  f"{rule_id} requires {root} from its declared ontology")
                        break
                    count = sum(
                        v in self.parents and v not in self.obsolete and
                        ((term["use_term"] and v == root) or
                         (term["allow_children"] and self.is_descendant(v, root)))
                        for v in accessions
                    )
                    result.append(count >= 1 and (term["is_repeatable"] or count == 1))
                else:
                    logic = rule["cv_terms_combination_logic"]
                    satisfied = {"AND": all(result), "OR": any(result), "XOR": sum(result) == 1}[logic]
                    if rule_id == "contact_must":
                        rep.warn("contact_mapping_conflict", "mzpeak_index.json",
                                 f"{path}: dedicated-field and contact parameter requirements conflict; "
                                 f"literal contact_must satisfied={satisfied}")
                    elif not satisfied:
                        code = "software_name_cardinality" if rule_id == "software_must" else "file_cv_rule"
                        rep.error(code, "mzpeak_index.json", f"{path}: {rule_id} fails for {accessions}")


def _mapping_values(record, parts, path=""):
    """Resolve the draft mapping syntax, including components[component_type=analyzer]."""
    if not parts:
        yield record, path
        return
    field, bracket, selector = parts[0].partition("[")
    if not isinstance(record, dict) or field not in record or record[field] is None:
        return
    value = record[field]
    if not bracket:
        yield from _mapping_values(value, parts[1:], f"{path}/{field}")
        return
    if not isinstance(value, list):
        return  # JSON Schema reports this type error.
    key, _, wanted = selector.removesuffix("]").partition("=")
    for i, item in enumerate(value):
        if not key or (isinstance(item, dict) and item.get(key) == wanted):
            yield from _mapping_values(item, parts[1:], f"{path}/{field}[{i}]")


class Report:
    def __init__(self, archive):
        self.archive = str(archive)
        self.errors, self.warnings = [], []
        self.counts = Counter()
        self._seen = Counter()

    def _add(self, bucket, level, code, member, msg):
        self.counts[f"{level}:{code}"] += 1
        self._seen[(level, code)] += 1
        if self._seen[(level, code)] <= MAX_MSGS:
            bucket.append({"code": code, "member": member, "message": msg})

    def error(self, code, member, msg):
        self._add(self.errors, "error", code, member, msg)

    def warn(self, code, member, msg):
        self._add(self.warnings, "warning", code, member, msg)

    def as_dict(self):
        n_err = sum(v for k, v in self.counts.items() if k.startswith("error:"))
        n_warn = sum(v for k, v in self.counts.items() if k.startswith("warning:"))
        return {"archive": self.archive, "ok": n_err == 0, "n_errors": n_err,
                "n_warnings": n_warn, "errors": self.errors,
                "warnings": self.warnings, "counts": dict(sorted(self.counts.items()))}


# ---------------------------------------------------------------- spec / schema

class Spec:
    def __init__(self, spec_dir):
        sdir = Path(spec_dir) / "schema"
        if not sdir.is_dir():
            raise SystemExit(f"no schema/ directory under {spec_dir}")
        self.schemas = {p.stem: json.loads(p.read_text("utf-8")) for p in sorted(sdir.glob("*.json"))}
        reg = Registry()  # no `retrieve`: unknown URIs are Unresolvable, never fetched
        for name, s in self.schemas.items():
            res = Resource.from_contents(s, default_specification=_draft7())
            reg = reg.with_resource(REMOTE + name + ".json", res)
            reg = reg.with_resource((sdir / (name + ".json")).resolve().as_uri(), res)
            if "$id" in s:
                reg = reg.with_resource(s["$id"], res)
        self.registry = reg
        self.ref_errors = self._check_refs()
        self.validators = {n: Draft7Validator(self.schemas[n], registry=reg)
                           for n in ("mzpeak_index", "array_index")}

    def uri(self, name):
        return REMOTE + name + ".json"

    def _check_refs(self):
        errs, total = [], 0
        for name, s in self.schemas.items():
            resolver = self.registry.resolver(self.uri(name))
            for ref in _iter_refs(s):
                total += 1
                try:
                    resolver.lookup(ref)
                except Unresolvable as e:
                    errs.append(f"{name}.json: unresolved $ref {ref!r} ({type(e).__name__})")
        self.n_refs = total
        return errs

    def validate(self, name, inst):
        return sorted(self.validators[name].iter_errors(inst), key=lambda e: list(e.absolute_path))

    def key_walk(self, inst):
        """Collect x-key-space values and x-references uses, guided by the schema."""
        spaces, refs = defaultdict(list), []
        self._walk(self.schemas["mzpeak_index"], inst, "", self.registry.resolver(self.uri("mzpeak_index")),
                   spaces, refs, 0)
        return spaces, refs

    def _walk(self, schema, inst, path, resolver, spaces, refs, depth):
        if not isinstance(schema, dict) or depth > 64:
            return
        if "$ref" in schema:
            try:
                r = resolver.lookup(schema["$ref"])
            except Unresolvable:
                return  # reported by _check_refs
            self._walk(r.contents, inst, path, r.resolver, spaces, refs, depth + 1)
        if "x-key-space" in schema and inst is not None:
            spaces[schema["x-key-space"]].append((path, inst))
        if "x-references" in schema and inst is not None:
            if isinstance(inst, list):
                refs.extend((schema["x-references"], f"{path}/{i}", value)
                            for i, value in enumerate(inst) if value is not None)
            else:
                refs.append((schema["x-references"], path, inst))
        if isinstance(inst, dict):
            for k, sub in schema.get("properties", {}).items():
                if k in inst:
                    self._walk(sub, inst[k], f"{path}/{k}", resolver, spaces, refs, depth + 1)
        elif isinstance(inst, list) and isinstance(schema.get("items"), dict):
            for i, v in enumerate(inst):
                self._walk(schema["items"], v, f"{path}/{i}", resolver, spaces, refs, depth + 1)


def _draft7():
    from referencing.jsonschema import DRAFT7
    return DRAFT7


def _iter_refs(node):
    if isinstance(node, dict):
        for k, v in node.items():
            if k == "$ref" and isinstance(v, str):
                yield v
            else:
                yield from _iter_refs(v)
    elif isinstance(node, list):
        for v in node:
            yield from _iter_refs(v)


# ---------------------------------------------------------------- containers

class ZipArchive:
    """Packed archive; members are zero-copy slices of one mmap."""

    def __init__(self, path, rep):
        self.buf = None
        self.fh = open(path, "rb")
        self.mm = mmap.mmap(self.fh.fileno(), 0, access=mmap.ACCESS_READ) if os.path.getsize(path) else b""
        self.buf = pa.py_buffer(self.mm)
        self.members = {}
        try:
            zf = zipfile.ZipFile(self.fh)
        except Exception:
            self.close()
            raise
        seen = Counter()
        for info in zf.infolist():
            if info.is_dir():
                continue
            name = info.filename
            seen[name] += 1
            rep.counts["zip_members"] += 1
            if info.compress_type != zipfile.ZIP_STORED:
                rep.error("zip_not_stored", name, f"compression method {info.compress_type} (container.md: MUST be uncompressed)")
            if info.flag_bits & 0x1:
                rep.error("zip_encrypted", name, "ZIP encryption MUST NOT be used (container.md)")
            if not name.isascii() and not info.flag_bits & 0x800:
                rep.error("zip_name_not_utf8", name, "non-ASCII name without UTF-8 flag (container.md)")
            start = self._data_offset(info, rep)
            if start is not None:
                self.members[name] = (start, info.file_size)  # last instance wins
        for name, n in seen.items():
            if n > 1:
                rep.warn("zip_duplicate_name", name, f"{n} entries; using the last (conformance.md SHOULD)")

    def _data_offset(self, info, rep):
        off = info.header_offset
        hdr = bytes(self.mm[off:off + 30])
        if len(hdr) < 30 or hdr[:4] != b"PK\x03\x04":
            rep.error("zip_bad_local_header", info.filename, f"no local header at {off}")
            return None
        n, m = struct.unpack("<HH", hdr[26:30])
        start = off + 30 + n + m
        if start + info.file_size > len(self.mm):
            rep.error("zip_truncated", info.filename, "member extends past end of file")
            return None
        return start

    def names(self):
        return list(self.members)

    def get(self, name):
        start, size = self.members[name]
        return self.buf.slice(start, size)

    def close(self):
        self.buf = None
        if isinstance(self.mm, mmap.mmap):
            try:
                self.mm.close()
            except BufferError:  # a pyarrow buffer still exports it; GC will release
                pass
        self.fh.close()


class DirArchive:
    def __init__(self, path, rep):
        self.root = Path(path)
        self._maps = []
        self.members = sorted(p.relative_to(self.root).as_posix() for p in self.root.rglob("*") if p.is_file())
        rep.counts["dir_members"] = len(self.members)

    def names(self):
        return list(self.members)

    def get(self, name):
        p = self.root / name
        if p.stat().st_size == 0:
            return pa.py_buffer(b"")
        fh = open(p, "rb")
        mm = mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ)
        self._maps.append((fh, mm))
        return pa.py_buffer(mm)

    def close(self):
        for fh, mm in self._maps:
            try:
                mm.close()
            except BufferError:
                pass
            fh.close()


def sha512(buf):
    h = hashlib.sha512()
    mv = memoryview(buf)
    for i in range(0, len(mv), 1 << 24):
        h.update(mv[i:i + (1 << 24)])
    return h.hexdigest()


# ---------------------------------------------------------------- checks

def check_archive(path, spec, ontology=None, deep=False, deep_max_chunks=None):
    rep = Report(path)
    ctx = {"deep": {} if deep else None, "deep_max_chunks": deep_max_chunks}
    try:
        arc = DirArchive(path, rep) if os.path.isdir(path) else ZipArchive(path, rep)
    except (OSError, zipfile.BadZipFile, ValueError) as e:
        rep.error("archive_unreadable", None, str(e))
        return rep.as_dict()
    try:
        _check(arc, spec, rep, ontology, ctx)
    except Exception as e:  # noqa: BLE001 - a gate must report, not crash, on hostile input
        rep.error("checker_exception", None, f"{type(e).__name__}: {e}")
    finally:
        arc.close()
    out = rep.as_dict()
    if deep:
        out["deep_signal"] = deep_summary(ctx, rep)
        out["ok"] = out["ok"] and out["deep_signal"]["status"] in ("pass", "not_applicable")
    return out


def _check(arc, spec, rep, ontology, deep_ctx=None):
    names = set(arc.names())
    if "mzpeak_index.json" not in names:
        rep.error("index_missing", None, "mzpeak_index.json not at archive root (conformance.md)")
        return
    try:
        idx = json.loads(arc.get("mzpeak_index.json").to_pybytes().decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as e:
        rep.error("index_unparsable", "mzpeak_index.json", f"not UTF-8 JSON: {e}")
        return
    for e in spec.validate("mzpeak_index", idx):
        rep.error("index_schema", "mzpeak_index.json", f"/{'/'.join(map(str, e.absolute_path))}: {e.message}")
    if not isinstance(idx, dict):
        return
    files = [f for f in idx.get("files", []) if isinstance(f, dict) and isinstance(f.get("name"), str)]
    meta = idx.get("metadata") if isinstance(idx.get("metadata"), dict) else {}
    for contact, path in _mapping_values(idx, ["metadata", "file_description", "contacts[]"]):
        repeated = sorted({accession for accession, _ in _mapping_values(contact, ["parameters[]", "accession"])
                           if isinstance(accession, str) and accession in {"MS:1000586", "MS:1000590"}})
        if repeated:
            rep.error("contact_dedicated_fields", "mzpeak_index.json",
                      f"{path}: {repeated} must use dedicated contact fields")
    if ontology is not None:
        ontology.check_file_rules(idx, spec.schemas["semantic_rules"]["cv_mapping_rule_list"], rep)

    spaces = check_keys(idx, spec, rep)
    cv_ids = {str(v) for _, v in spaces.get("cv", [])}
    prefixes = Counter()
    _collect_curies(idx, prefixes)

    listed = set()
    for f in files:
        name = f["name"]
        listed.add(name)
        if name.startswith("/") or "\\" in name or ".." in name.split("/") or re.match(r"^[A-Za-z]:", name):
            rep.error("member_path", name, "name must be relative to the archive root")
            continue
        if name not in names:
            rep.error("member_missing", name, "listed in files[] but absent")
            continue
        buf = arc.get(name)
        rep.counts["members_hashed"] += 1
        rep.counts["bytes_hashed"] += len(buf)
        if f.get("checksum") != sha512(buf):
            rep.error("checksum_mismatch", name, "SHA-512 differs from files[].checksum (conformance.md)")
    for name in sorted(names - listed - {"mzpeak_index.json"}):
        rep.warn("member_unlisted", name, "not listed in files[]")

    for f in files:
        for cm in f.get("column_mapping") or []:
            if isinstance(cm, dict) and cm.get("path") in ("time", "scan_start_time") and cm.get("unit") not in (None, "UO:0000031"):
                rep.error("time_unit", f["name"], f"{cm['path']} unit {cm.get('unit')} (conformance.md: minutes)")

    imaging = isinstance(meta.get("imaging"), dict) and meta["imaging"].get("is_imaging") is True
    if imaging:
        check_imaging_grid(meta, ontology, rep)

    # metadata tables first: their index ranges are the FK targets
    ranges = {}
    order = sorted((f for f in files if f["name"] in names and f.get("data_kind") in PARQUET_KINDS),
                   key=lambda f: f.get("data_kind") != "metadata")
    run = meta.get("run")
    default_processing = run.get("default_data_processing_id") if isinstance(run, dict) else None
    ctx = {"spec": spec, "ranges": ranges, "spaces": spaces, "default_processing": default_processing,
           "counts": {}, "count_unknown": {},
           "ontology": ontology, **(deep_ctx or {})}
    for f in order:
        pf = open_parquet(arc, f, rep)
        if pf is None:
            continue
        check_page_index(pf, f["name"], rep)
        check_column_mapping_paths(pf, f, rep)
        kind = f["data_kind"]
        if kind in SIGNAL_KINDS:
            check_signal(pf, f, ctx, prefixes, rep)
        elif kind in ("metadata", "scans", "precursors", "selected_ions", "products"):
            check_metadata(pf, f, ctx, rep)
            if imaging and kind == "scans" and f.get("entity_type") == "spectrum":
                check_imaging_positions(pf, f, rep)
    if imaging and not rep.counts["imaging_positioned_scans"]:
        rep.error("imaging_no_positions", None, "declared imaging archive has no scan with a paired XY position")
    check_point_counts(ctx, files, arc, names, rep)

    for p, n in sorted(prefixes.items()):
        if p not in cv_ids:
            rep.error("cv_undeclared", "mzpeak_index.json", f"CURIE prefix {p!r} used {n}x but not in metadata.cv_list (conformance.md)")
    for cv in idx.get("metadata", {}).get("cv_list", []):
        if not isinstance(cv, dict) or cv.get("id") not in prefixes:
            continue
        version = str(cv.get("version") or "").strip().lower()
        uri = str(cv.get("uri") or "").strip()
        if (version in {"", "unknown", "unspecified", "latest", "current", "n/a", "none"}
                or not uri or set(uri.split("/")) & {"master", "main", "latest", "HEAD"}):
            rep.error("cv_release", "mzpeak_index.json",
                      f"the writer must identify a fixed release of {cv['id']}: {uri!r}, {version!r}")
    rep.counts["cv_prefixes_used"] = len(prefixes)


def check_keys(idx, spec, rep):
    spaces, refs = spec.key_walk(idx)
    for space, items in spaces.items():
        # uniqueness is per list (index-file.md); group by parent list path
        by_list = defaultdict(Counter)
        for path, v in items:
            by_list[path.rsplit("/", 2)[0]][str(v)] += 1
        for lst, c in by_list.items():
            for v, n in c.items():
                if n > 1:
                    rep.error("id_duplicate", "mzpeak_index.json", f"{space} id {v!r} appears {n}x in {lst or '/'}")
        rep.counts[f"ids:{space}"] = len(items)
    known = {s: {str(v) for _, v in items} for s, items in spaces.items()}
    for space, path, v in refs:
        rep.counts["fk_checked:index"] += 1
        if str(v) not in known.get(space, set()):
            rep.error("fk_unresolved", "mzpeak_index.json", f"{path} = {v!r} not a {space} id")
    return spaces


def _collect_curies(node, out, key=None):
    if isinstance(node, dict):
        for k, v in node.items():
            _collect_curies(v, out, k)
    elif isinstance(node, list):
        for v in node:
            _collect_curies(v, out, key)
    elif isinstance(node, str) and key in CURIE_KEYS:
        m = CURIE.match(node)
        if m and not node.lower().startswith(("http:", "https:", "urn:", "file:")):
            out[m.group(1)] += 1


def open_parquet(arc, f, rep):
    name = f["name"]
    buf = arc.get(name)
    if len(buf) < 12 or buf.slice(0, 4).to_pybytes() != b"PAR1" or buf.slice(len(buf) - 4, 4).to_pybytes() != b"PAR1":
        rep.error("parquet_invalid", name, f"data_kind {f['data_kind']} requires a Parquet file")
        return None
    try:
        pf = pq.ParquetFile(pa.BufferReader(buf))
    except Exception as e:  # noqa: BLE001 - pyarrow raises several types
        rep.error("parquet_invalid", name, str(e))
        return None
    rep.counts["parquet_files"] += 1
    rep.counts["parquet_rows"] += pf.metadata.num_rows
    return pf


def check_page_index(pf, name, rep):
    md = pf.metadata
    for i in range(md.num_row_groups):
        rg = md.row_group(i)
        rep.counts["row_groups"] += 1
        if rg.num_rows == 0:
            rep.counts["row_groups_empty"] += 1
            continue
        for j in range(rg.num_columns):
            c = rg.column(j)
            rep.counts["column_chunks_checked"] += 1
            where = f"row group {i} column {c.path_in_schema}"
            if not c.has_column_index:
                rep.error("no_column_index", name, where)
            if not c.has_offset_index:
                rep.error("no_offset_index", name, where)
            if not c.is_stats_set:
                rep.error("no_statistics", name, where)


def _leaf_paths(schema):
    """Dotted paths of an Arrow schema, skipping list/item levels (index-file.md)."""
    out = set()

    def rec(t, prefix):
        while pa.types.is_list(t) or pa.types.is_large_list(t) or pa.types.is_fixed_size_list(t):
            t = t.value_type
        if pa.types.is_struct(t):
            for k in range(t.num_fields):
                fld = t.field(k)
                p = f"{prefix}.{fld.name}" if prefix else fld.name
                out.add(p)
                rec(fld.type, p)
    for fld in schema:
        out.add(fld.name)
        rec(fld.type, fld.name)
    return out


def check_column_mapping_paths(pf, f, rep):
    paths = None
    for cm in f.get("column_mapping") or []:
        if isinstance(cm, dict) and isinstance(cm.get("path"), str):
            paths = paths or _leaf_paths(pf.schema_arrow)
            rep.counts["column_mappings"] += 1
            if cm["path"] not in paths:
                rep.warn("column_mapping_dangling", f["name"], f"path {cm['path']!r} not in schema")


def _scan(pf, columns, batch_size=BATCH):
    """Bounded batches of the given (possibly nested, dotted) columns."""
    for b in pf.iter_batches(batch_size=batch_size, columns=columns):
        yield b


def _field(batch, path):
    parts = path.split(".")
    arr = batch.column(batch.schema.get_field_index(parts[0]))
    for p in parts[1:]:
        if isinstance(arr, pa.ChunkedArray):
            arr = arr.combine_chunks()
        arr = arr.field(p)
    return arr


def _is_uint(t):
    return pa.types.is_unsigned_integer(t)


def check_imaging_grid(meta, ontology, rep):
    member = "mzpeak_index.json"
    ims_source = r"https://raw\.githubusercontent\.com/imzML/imzML/[0-9a-fA-F]{40}/imagingMS\.obo"
    if not any(isinstance(cv, dict) and cv.get("id") == "IMS" and
               re.fullmatch(ims_source, str(cv.get("uri"))) for cv in meta.get("cv_list", [])):
        rep.error("imaging_cv", member, "declared imaging archives require the pinned 40-character IMS commit URI")

    grids = 0
    for settings in meta.get("scan_settings_list") or []:
        if not isinstance(settings, dict):
            continue
        axes = []
        for param in settings.get("parameters") or []:
            if not isinstance(param, dict):
                continue
            acc = param.get("accession")
            if acc in ("IMS:1000042", "IMS:1000043"):
                axes.append(acc)
                v = param.get("value")
                positive_integer = (type(v) is int and v >= 1 or
                                    isinstance(v, float) and v >= 1 and v.is_integer() or
                                    isinstance(v, str) and re.fullmatch(r"[+]?0*[1-9][0-9]*", v.strip()))
                if not positive_integer:
                    rep.error("imaging_pixel_count", member, f"{acc} requires an integer count of at least one")
            elif acc in ("IMS:1000044", "IMS:1000045", "IMS:1000046", "IMS:1000047"):
                unit = param.get("unit")
                if not isinstance(unit, str) or not unit:
                    rep.error("imaging_length_unit", member, f"{acc} has no unit of length")
                elif ontology is not None:
                    term = ontology.aliases.get(unit, unit)
                    if term in ontology.obsolete or not ontology.is_descendant(term, "UO:0000001"):
                        rep.error("imaging_length_unit", member, f"{acc} uses {unit}, which is not a known length unit")
        if axes:
            grids += 1
            if sorted(axes) != ["IMS:1000042", "IMS:1000043"]:
                rep.error("imaging_grid_axes", member, "grid settings must contain one pixel count for each of x and y")
    if grids != 1:
        rep.error("imaging_grid_count", member, f"expected one settings entry describing the grid, found {grids}")


def check_imaging_positions(pf, facet, rep):
    schema = pf.schema_arrow
    member = facet["name"]
    mappings = {(m.get("path"), m.get("accession")) for m in facet.get("column_mapping") or [] if isinstance(m, dict)}
    for column, term in (("position_x", "IMS:1000050"), ("position_y", "IMS:1000051"), ("position_z", "IMS:1000052")):
        if column == "position_z" and column not in schema.names:
            continue
        if column not in schema.names or not pa.types.is_integer(schema.field(column).type):
            rep.error("imaging_position_type", member, f"{column} must be an integer column")
        if (column, term) not in mappings:
            rep.error("imaging_position_mapping", member, f"{column} must be mapped to {term}")
    if {"position_x", "position_y"}.issubset(schema.names):
        for batch in _scan(pf, ["position_x", "position_y"]):
            x = pc.is_valid(batch.column("position_x"))
            y = pc.is_valid(batch.column("position_y"))
            if pc.any(pc.not_equal(x, y)).as_py():
                rep.error("imaging_position_pair", member, "a scan has only one of position_x and position_y")
            rep.counts["imaging_positioned_scans"] += pc.sum(pc.and_(x, y)).as_py() or 0


def check_metadata(pf, f, ctx, rep):
    name, kind, ent = f["name"], f["data_kind"], f.get("entity_type")
    cols = pf.schema_arrow.names
    first = "index" if kind == "metadata" else "source_index"
    if not cols or cols[0] != first:
        rep.error("metadata_first_column", name, f"first column must be {first!r}, got {cols[:1]} (metadata-tables.md)")
        return
    if not pa.types.is_integer(pf.schema_arrow.field(first).type):
        rep.error("metadata_key_type", name, f"{first} must be integer")
        return
    want = [first]
    fks = {}
    if ent == "spectrum" and kind in ("precursors", "selected_ions") and "precursor_index" in cols:
        fks["precursor_index"] = ("range", "spectrum")
    if "data_processing_id" in cols:
        fks["data_processing_id"] = ("space", "data_processing_method")
    if "instrument_configuration_id" in cols:
        fks["instrument_configuration_id"] = ("space", "instrument_configuration")
    want += list(fks)
    ranges, spaces = ctx["ranges"], ctx["spaces"]
    known = {k: {str(v) for _, v in spaces.get(k, [])} for k in ("data_processing_method", "instrument_configuration")}
    expect, n = None, 0
    target = ranges.get(ent)
    for b in _scan(pf, want):
        key = b.column(0)
        if key.null_count:
            rep.error("metadata_key_null", name, f"{first} has nulls")
        v = key.to_numpy(zero_copy_only=False)
        n += len(v)
        if kind == "metadata" and len(v):
            if expect is None:
                expect = int(v[0])
                if ent == "spectrum" and expect != 0:
                    rep.error("metadata_index_start", name, f"spectrum index starts at {expect}, not 0 (spectra.md)")
            seq = np.arange(expect, expect + len(v), dtype=np.int64)
            if not np.array_equal(v.astype(np.int64, copy=False), seq):
                bad = int(np.argmax(v.astype(np.int64) != seq))
                rep.error("metadata_index_sequence", name, f"row {n - len(v) + bad}: index {v[bad]} != {seq[bad]} (+1 per entry)")
                expect = int(v[-1]) + 1
            else:
                expect += len(v)
        elif kind != "metadata" and target is not None and len(v):
            vv = v.astype(np.int64, copy=False)
            out = (vv < target[0]) | (vv > target[1])
            rep.counts["fk_checked:source_index"] += len(vv)
            if out.any():
                rep.error("fk_source_index", name, f"{int(out.sum())} source_index values outside {ent} index {target}")
        for col, (how, tgt) in fks.items():
            a = b.column(b.schema.get_field_index(col))
            if how == "range":
                r = ranges.get(tgt)
                if r is None:
                    continue
                vals = a.drop_null().to_numpy(zero_copy_only=False).astype(np.int64)
                rep.counts[f"fk_checked:{col}"] += len(vals)
                bad = (vals < r[0]) | (vals > r[1])
                if bad.any():
                    rep.error(f"fk_{col}", name, f"{int(bad.sum())} values outside {tgt} index {r}")
            else:
                vals = {str(x) for x in a.drop_null().unique().to_pylist()}
                rep.counts[f"fk_checked:{col}"] += len(vals)
                if (col == "data_processing_id" and kind == "metadata" and ent in ("spectrum", "wavelength_spectrum", "chromatogram")
                        and ctx.get("default_processing") in vals):
                    rep.error("redundant_processing_id", name,
                              f"{ent} data_processing_id must be null when it equals the run default")
                missing = vals - known[tgt]
                if missing:
                    rep.error(f"fk_{col}", name, f"unknown {tgt} ids {sorted(missing)[:5]}")
    if kind == "metadata":
        if ent in ranges:
            rep.warn("metadata_duplicate", name, f"second metadata table for {ent}")
        ranges[ent] = (expect - n, expect - 1) if n else (0, -1)
        rep.counts[f"entities:{ent}"] = n
    elif target is None:
        rep.warn("fk_no_target", name, f"no metadata table for entity {ent!r}; source_index not resolved")


def check_signal(pf, f, ctx, prefixes, rep):
    name, kind, ent = f["name"], f["data_kind"], f.get("entity_type")
    key = f"{ent}_array_index".encode()
    kv = pf.metadata.metadata or {}
    if key not in kv:
        rep.error("array_index_missing", name, f"no {key.decode()} key-value metadata (signal-data.md)")
        return
    try:
        ai = json.loads(kv[key].decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as e:
        rep.error("array_index_unparsable", name, str(e))
        return
    errs = ctx["spec"].validate("array_index", ai)
    for e in errs:
        rep.error("array_index_schema", name, f"/{'/'.join(map(str, e.absolute_path))}: {e.message}")
    if errs:
        return
    _collect_curies(ai, prefixes)
    prefix, entries = ai["prefix"], ai["entries"]
    rep.counts["array_index_entries"] += len(entries)
    if prefix not in ("point", "chunk"):
        rep.error("array_index_prefix", name, f"prefix {prefix!r} is neither 'point' nor 'chunk' (conformance.md)")
        return
    schema = pf.schema_arrow
    if prefix not in schema.names or not pa.types.is_struct(schema.field(prefix).type):
        rep.error("layout_root", name, f"no struct column {prefix!r}")
        return
    root = schema.field(prefix).type
    children = [root.field(i).name for i in range(root.num_fields)]
    paths = _leaf_paths(schema)
    shape_bad = False
    for e in entries:
        if ctx["ontology"] is not None:
            ctx["ontology"].check_entry(e, name, rep)
        if not e["path"].startswith(prefix + "."):
            rep.error("array_path_prefix", name, f"{e['path']} not under {prefix}")
            shape_bad = True
        elif e["path"] not in paths:
            rep.error("array_path_missing", name, f"{e['path']} not in Parquet schema")
            shape_bad = True
        if e.get("context") != ent:
            rep.warn("array_context", name, f"{e['path']} context {e.get('context')!r} != entity_type {ent!r}")

    idx_path = f"{prefix}.{ent}_index"
    idx_entries = [e for e in entries if e["path"] == idx_path]
    # The role and PSI-MS type are defined on the descriptor (signal-data.md,
    # Indexing). Excluding it from the layout-family check does not assign its role.
    if not idx_entries:
        rep.error("entity_index_entry_absent", name, f"no array-index entry for {idx_path}")
    elif len(idx_entries) > 1:
        rep.error("entity_index_entry", name, f"{len(idx_entries)} entries for {idx_path}")
    for ie in idx_entries[:1]:
        if ie["buffer_format"] != "index" or ie["array_type"] != "MS:1003870" or ie["data_type"] != "MS:1000522":
            rep.error("entity_index_entry", name, "index entry needs buffer_format index, MS:1003870, MS:1000522 (signal-data.md)")
    if not children or children[0] != f"{ent}_index":
        rep.error("entity_index_first", name, f"first column under {prefix} is {children[:1]} (layouts: MUST be {ent}_index)")
        return
    t_idx = root.field(f"{ent}_index").type
    if not (_is_uint(t_idx) and t_idx.bit_width == 64):
        rep.error("entity_index_type", name, f"{idx_path} is {t_idx}, must be unsigned 64-bit (signal-data.md)")
    for e in entries:
        if e["path"] == idx_path or e["buffer_format"] != "index":
            continue
        if e["array_type"] == "MS:1000595":  # parallel time index
            leaf = e["path"].split(".", 1)[1]
            t = root.field(leaf).type if leaf in children else None
            if e.get("unit") != "UO:0000031":
                rep.error("time_unit", name, f"{e['path']} unit {e.get('unit')} must be UO:0000031")
            if t is not None and not pa.types.is_float64(t):
                rep.error("time_index_type", name, f"{e['path']} is {t}, must be float64")

    others = [e for e in entries if e["buffer_format"] != "index"]
    if prefix == "point":
        bad = [e["path"] for e in others if e["buffer_format"] != "point"]
        if bad:
            rep.error("layout_mixed", name, f"point layout with non-point entries {bad}")
            shape_bad = True
    else:
        bad = [e["path"] for e in others if not e["buffer_format"].startswith("chunk_")]
        if bad:
            rep.error("layout_mixed", name, f"chunk layout with non-chunk entries {bad}")
            shape_bad = True
        for bf in ("chunk_start", "chunk_end", "chunk_encoding", "chunk_values"):
            c = sum(e["buffer_format"] == bf for e in others)
            if c != 1:
                rep.error("chunk_columns", name, f"{bf} appears {c}x, MUST be exactly once (signal-data.md)")
                shape_bad = True
    if shape_bad:
        return  # don't scan data whose declared shape is already wrong

    # The entity index is always the outermost key. Ranked non-index arrays are then
    # compared lexicographically in rank order; writers differ on whether the main axis
    # is rank 0 or 1 (signal-data.md text vs. examples), and the order is what matters.
    ranks = sorted((e for e in others if isinstance(e.get("sorting_rank"), int)),
                   key=lambda e: e["sorting_rank"])
    by_bf = {e["buffer_format"]: e for e in others}
    count_col = None  # point layout: one row per point
    if prefix == "chunk":
        sec = [e for e in others if e["buffer_format"] == "chunk_secondary" and not e.get("transform")]
        for e in sec:
            leaf = e["path"].split(".", 1)[1]
            t = root.field(leaf).type if leaf in children else None
            if t is not None and (pa.types.is_list(t) or pa.types.is_large_list(t)):
                count_col = e["path"]
                break
    scan_signal(pf, name, ent, kind, prefix, idx_path, ranks, by_bf, count_col, ctx, rep)
    if ctx.get("deep") is not None and prefix == "chunk":
        decoded = deep_signal(pf, f, ent, prefix, entries, ctx, prefixes, rep)
        if decoded is not None:  # decoded main-axis lengths replace the single-array count
            ctx["counts"][(ent, kind)], ctx["count_unknown"][(ent, kind)] = decoded


def _lex_violations(cols, same):
    """Count consecutive-row pairs (i-1,i) with same entity whose rank tuple decreases."""
    if len(cols[0]) < 2:
        return 0
    decided = np.zeros(len(cols[0]) - 1, dtype=bool)
    bad = np.zeros_like(decided)
    for c in cols:
        lt = c[1:] < c[:-1]
        gt = c[1:] > c[:-1]
        bad |= ~decided & lt
        decided |= lt | gt
    return int((bad & same).sum())


def scan_signal(pf, name, ent, kind, prefix, idx_path, ranks, by_bf, count_col, ctx, rep):
    target = ctx["ranges"].get(ent)
    cols = [idx_path]
    rank_paths = [e["path"] for e in ranks] if prefix == "point" else []
    cols += rank_paths
    cs = by_bf.get("chunk_start", {}).get("path") if prefix == "chunk" else None
    ce = by_bf.get("chunk_end", {}).get("path") if prefix == "chunk" else None
    cols += [c for c in (cs, ce, count_col) if c]
    cols = list(dict.fromkeys(cols))
    prev_idx = None
    carry = None  # last non-null rank tuple row (idx, values...)
    prev_chunk = None  # (idx, start, end)
    counts = Counter()  # entity index -> points written
    n_rank_bad = n_chunk_bad = n_order_bad = n_fk_bad = 0
    for b in _scan(pf, cols):
        idx = _field(b, idx_path)
        if idx.null_count:
            rep.error("entity_index_null", name, f"{idx_path} has nulls")
            idx = idx.fill_null(0)
        iv = idx.to_numpy(zero_copy_only=False).astype(np.uint64)
        if len(iv) == 0:
            continue
        rep.counts["signal_rows_scanned"] += len(iv)
        seq = iv if prev_idx is None else np.concatenate([[prev_idx], iv])
        n_order_bad += int((seq[1:] < seq[:-1]).sum())
        prev_idx = iv[-1]
        if target is not None:
            i64 = iv.astype(np.int64)
            n_fk_bad += int(((i64 < target[0]) | (i64 > target[1])).sum())
        if prefix == "point":
            u, c = np.unique(iv, return_counts=True)
            counts.update(dict(zip(u.tolist(), c.tolist())))
            if rank_paths:
                arrs = [_field(b, p) for p in rank_paths]
                valid = np.ones(len(iv), dtype=bool)
                for a in arrs:
                    if a.null_count:
                        valid &= ~a.is_null().to_numpy(zero_copy_only=False)
                vals = [a.fill_null(0).to_numpy(zero_copy_only=False)[valid] if a.null_count else
                        a.to_numpy(zero_copy_only=False)[valid] for a in arrs]
                ii = iv[valid]
                if carry is not None:
                    ii = np.concatenate([[carry[0]], ii])
                    vals = [np.concatenate([[cv], v]) for cv, v in zip(carry[1:], vals)]
                if len(ii):
                    n_rank_bad += _lex_violations(vals, ii[1:] == ii[:-1])
                    carry = (ii[-1], *[v[-1] for v in vals])
        else:
            if count_col:
                lens = pc.list_value_length(_field(b, count_col)).fill_null(0).to_numpy(zero_copy_only=False)
                u, inv = np.unique(iv, return_inverse=True)
                counts.update(dict(zip(u.tolist(), np.bincount(inv, weights=lens).astype(np.int64).tolist())))
            if cs and ce:
                s = _field(b, cs)
                e = _field(b, ce)
                valid = ~(s.is_null().to_numpy(zero_copy_only=False) | e.is_null().to_numpy(zero_copy_only=False))
                sv = s.fill_null(0).to_numpy(zero_copy_only=False)[valid].astype(np.float64)
                ev = e.fill_null(0).to_numpy(zero_copy_only=False)[valid].astype(np.float64)
                ii = iv[valid]
                n_chunk_bad += int((sv > ev).sum())
                if prev_chunk is not None:
                    ii = np.concatenate([[prev_chunk[0]], ii])
                    sv = np.concatenate([[prev_chunk[1]], sv])
                    ev = np.concatenate([[prev_chunk[2]], ev])
                if len(ii):
                    same = ii[1:] == ii[:-1]
                    n_chunk_bad += int((same & ((sv[1:] < sv[:-1]) | (sv[1:] < ev[:-1]))).sum())
                    prev_chunk = (ii[-1], sv[-1], ev[-1])
    if n_order_bad:
        rep.error("entity_index_order", name, f"{n_order_bad} descending steps in {idx_path} (rank 0 ascending, rows contiguous)")
    if n_fk_bad:
        rep.error("fk_entity_index", name, f"{n_fk_bad} rows reference {ent} indices outside metadata range {target}")
    elif target is None:
        rep.warn("fk_no_target", name, f"no metadata table for entity {ent!r}")
    if n_rank_bad:
        rep.error("sorting_rank_order", name, f"{n_rank_bad} row pairs violate ascending sorting ranks {rank_paths}")
    if n_chunk_bad:
        rep.error("chunk_order", name, f"{n_chunk_bad} chunks overlapping, descending, or start > end")
    rep.counts["sorting_rank_columns_checked"] += len(rank_paths)
    if prefix == "point" or count_col:
        ctx["counts"][(ent, kind)] = counts


def check_point_counts(ctx, files, arc, names, rep):
    col_for = {"data_arrays": "number_of_data_points", "peaks": "number_of_peaks"}
    meta = {f.get("entity_type"): f for f in files
            if f.get("data_kind") == "metadata" and f["name"] in names}
    for (ent, kind), counts in ctx["counts"].items():
        mf = meta.get(ent)
        col = col_for[kind]
        if mf is None:
            continue
        pf = pq.ParquetFile(pa.BufferReader(arc.get(mf["name"])))
        if col not in pf.schema_arrow.names:
            if ent == "spectrum" and counts:
                rep.error("count_column_missing", mf["name"], f"{col} absent but {kind} has data (spectra.md)")
            continue
        bad = checked = 0
        first_bad = None
        unknown = ctx["count_unknown"].get((ent, kind), ())
        for b in _scan(pf, ["index", col]):
            for i, v in zip(b.column(0).to_pylist(), b.column(1).to_pylist()):
                if i in unknown:  # deep audit could not decode every chunk: counted as unchecked there
                    continue
                have = counts.get(i, 0)
                checked += 1
                # null = not recorded: only an error when points exist for a spectrum (spectra.md MUST)
                if (v is None and have and ent == "spectrum") or (v is not None and v != have):
                    bad += 1
                    first_bad = first_bad or (i, v, have)
        rep.counts[f"counts_checked:{ent}:{kind}"] = checked
        if bad:
            i, v, have = first_bad
            rep.error("count_mismatch", mf["name"], f"{bad} {ent} rows: {col} != points in {kind} (first: index {i}: {v} vs {have})")


# ---------------------------------------------------------------- deep signal audit (--deep-signal)
#
# Opt-in. For every chunk row of every chunk-layout signal file, decode the main axis according to
# the row's chunk_encoding (chunked-layout.md "Chunk encodings"), then require every parallel array
# of that chunk to decode to exactly as many values (signal-data.md "Sorted arrays and axes":
# arrays shorter or longer than the axis MUST be auxiliary arrays). Columns are grouped by array
# identity (array_type, array_name, data_type, unit, data_processing_id), the fields a
# chunk_transform MUST share with the array it encodes; roles come from array-index paths only.
# What cannot be decoded (unknown CV terms, a missing optional decoder, --deep-max-chunks) is
# counted as unchecked and makes the deep status "incomplete", never "pass".

BASIC, DELTA, NP_LINEAR, NP_PIC, NP_SLOF, GRID = (
    "MS:1000576", "MS:1003089", "MS:1002312", "MS:1002313", "MS:1002314", "MS:1003826")
GRID_LINEAR, GRID_SQRT = "MS:1003824", "MS:1003825"
MAIN_ENCODINGS = (BASIC, DELTA, NP_LINEAR, GRID)
EPS = {32: float(np.finfo(np.float32).eps), 64: float(np.finfo(np.float64).eps)}
DEEP_ERRORS = {
    "deep_bounds": "decoded main-axis values outside [chunk_start, chunk_end]",
    "deep_order": "descending steps of the decoded main axis inside a chunk",
    "deep_start": "chunks whose first decoded value != chunk_start (chunked-layout.md MUST)",
    "deep_end": "chunks whose last decoded value != chunk_end (inclusive end)",
    "deep_all_null": "chunks whose decoded main axis is entirely null",
    "deep_null_run": "runs of three or more nulls in a chunk's main axis (signal-data.md MUST NOT)",
    "deep_transform_empty": "rows whose chunk_encoding selects an empty or null transform column",
    "deep_corrupt": "transform payloads that do not decode (Numpress buffer, SLOF byte count)",
    "deep_grid_invalid": "grid rows with a null struct, empty or null indices, or indices past uint32",
    "deep_alternative_length": "rows where alternative columns of one array disagree in length",
    "deep_partial_array": "entities whose array is present in some chunks and absent in others",
}

try:  # optional: MS-Numpress linear/PIC decoding; the SLOF length needs no decoder
    import pynumpress
except ImportError:
    pynumpress = None


def _identity(e):
    return tuple(e.get(k) for k in ("array_type", "array_name", "data_type", "unit", "data_processing_id"))


def _arr(a):
    return a.combine_chunks() if isinstance(a, pa.ChunkedArray) else a


def _list_parts(a):
    """List array -> (values, valid, parent row, row length, row null)."""
    a = _arr(a)
    lens = pc.list_value_length(a)
    absent = lens.is_null().to_numpy(zero_copy_only=False)
    lens = lens.fill_null(0).to_numpy(zero_copy_only=False).astype(np.int64)
    flat = a.flatten()
    parent = pc.list_parent_indices(a).to_numpy(zero_copy_only=False).astype(np.int64)
    if flat.null_count:
        valid = ~flat.is_null().to_numpy(zero_copy_only=False)
        flat = flat.fill_null(0)
    else:
        valid = np.ones(len(flat), bool)
    return flat.to_numpy(zero_copy_only=False), valid, parent, lens, absent


def _float_bits(t):
    while pa.types.is_list(t) or pa.types.is_large_list(t):
        t = t.value_type
    return 32 if pa.types.is_float32(t) else 64


def _check_decoded(v, valid, parent, rows, start, end, tol, bad):
    """Decoded main axis (start included) of `rows`, sorted by row: within [start, end],
    nondecreasing, first non-null == start and last non-null == end, each within tol[row]."""
    if not valid.all():
        v, parent = v[valid], parent[valid]
    v, p = v.astype(np.float64, copy=False), parent
    same = p[1:] == p[:-1]
    bad["deep_all_null"] += len(rows) - (len(p) - int(same.sum()))  # p is sorted by row
    if not len(v):
        return
    t = tol[p]
    bad["deep_bounds"] += int(((v < start[p] - t) | (v > end[p] + t)).sum())
    bad["deep_order"] += int((same & (v[1:] < v[:-1])).sum())
    first, last = np.r_[True, ~same], np.r_[~same, True]
    bad["deep_start"] += int((np.abs(v[first] - start[p[first]]) > t[first]).sum())
    bad["deep_end"] += int((np.abs(v[last] - end[p[last]]) > t[last]).sum())


def _null_runs(valid, parent):
    """Runs of >= 3 nulls within one chunk (signal-data.md "Decoding null pairs")."""
    if len(valid) < 3:
        return 0
    z = (~valid).astype(np.int8)
    same = (parent[2:] == parent[1:-1]) & (parent[1:-1] == parent[:-2])
    return int((same & (z[2:] + z[1:-1] + z[:-2] == 3)).sum())


def _spec_delta_decode(data, start):
    """null_delta_decode of chunked-layout.md "Delta encoding", None = null."""
    acc, last = [], start
    if data and data[0] is None:
        if len(data) > 1 and data[1] is None:
            acc.append(start)  # started at a non-null value immediately followed by a null pair
        last = None
    else:
        acc.append(start)
    for item in data:
        if item is not None and last is not None:
            last = item + last
        else:
            last = item
        acc.append(last)
    return acc


def _np_linear(raw):
    """MS-Numpress linear decode. pynumpress 0.1.5 rejects the reference format's 8-byte (no
    value) and 12-byte (one value) buffers, so those are read here: an 8-byte big-endian fixed
    point, then the first value as a 4-byte little-endian integer."""
    if len(raw) in (8, 12):
        fp = struct.unpack(">d", raw[:8].tobytes())[0]
        return np.array([] if len(raw) == 8 else [struct.unpack("<I", raw[8:12].tobytes())[0] / fp])
    return pynumpress.decode_linear(raw)


def _numpress_rows(a, rows, decoder, out_len, bad, keep=None):
    """Decode Numpress byte lists of `rows`; sets out_len[row]; optionally keeps the values."""
    vals, _, _, lens, absent = _list_parts(a)
    offs = np.r_[0, np.cumsum(lens)]
    for r in rows:
        raw = vals[offs[r]:offs[r + 1]].astype(np.uint8)
        try:
            dec = decoder(raw)
        except (ValueError, struct.error, ZeroDivisionError):
            bad["deep_corrupt"] += 1
            continue
        out_len[r] = len(dec)
        if keep is not None:
            keep.append((r, dec, struct.unpack(">d", raw[:8].tobytes())[0]))


def _carrier(a, tx, n, bad):
    """One column carrying an array: (decoded length, present, unknown) per row.
    present = non-null and non-empty; unknown = present but not decodable here."""
    a = _arr(a)
    if pa.types.is_struct(a.type):  # grid struct: one value per stored index
        if "indices" not in [a.type.field(i).name for i in range(a.type.num_fields)]:
            nn = ~a.is_null().to_numpy(zero_copy_only=False)
            return np.zeros(n, np.int64), nn, nn
        lens = pc.list_value_length(a.field("indices"))
        present = ~(a.is_null().to_numpy(zero_copy_only=False) | lens.is_null().to_numpy(zero_copy_only=False))
        lens = lens.fill_null(0).to_numpy(zero_copy_only=False).astype(np.int64)
        present &= lens > 0
        return lens, present, np.zeros(n, bool) if tx in (None, GRID) else present
    lens = pc.list_value_length(a)
    present = ~lens.is_null().to_numpy(zero_copy_only=False)
    lens = lens.fill_null(0).to_numpy(zero_copy_only=False).astype(np.int64)
    present &= lens > 0
    none = np.zeros(n, bool)
    if not tx:
        return lens, present, none
    if tx == NP_SLOF:  # 8-byte fixed point, then 2 bytes per value
        ok = (lens >= 8) & ((lens - 8) % 2 == 0)
        bad["deep_corrupt"] += int((present & ~ok).sum())
        return np.where(ok, (lens - 8) // 2, -1), present, none
    if tx in (NP_LINEAR, NP_PIC) and pynumpress is not None:
        out = np.full(n, -1, np.int64)
        dec = _np_linear if tx == NP_LINEAR else pynumpress.decode_pic
        _numpress_rows(a, np.flatnonzero(present), dec, out, bad)
        return out, present, none
    return lens, present, present  # unknown transform or decoder unavailable


TDF_MZ_GRID = "MS:1004031"
TDF_MOBILITY_GRID = "MS:1004030"


def _tdf_grid_values(coefficients, indices, term):
    """Evaluate PSI-MS model coefficients at the selected absolute indices."""
    with np.errstate(divide="ignore", invalid="ignore", over="ignore"):
        if term == TDF_MOBILITY_GRID:
            c6, c7, intercept, slope = coefficients.T
            voltage = intercept + slope * indices
            return voltage / (c7 + c6 * voltage)
        c0, beta, c2, c3, c4, slope, intercept = coefficients.T
        clock = slope * indices + intercept
        root = (clock - c0) / beta
        for _ in range(8):
            residual = c0 + beta * root + c2 * root**2 + c3 * root**3 - clock
            root -= residual / (beta + 2 * c2 * root + 3 * c3 * root**2)
        # Reject an unsolved root before testing agreement with stored bounds.
        residual = np.abs(c0 + beta * root + c2 * root**2 + c3 * root**3 - clock)
        return np.where((root >= 0) & (residual <= 1e-10 * np.maximum(1, np.abs(clock))),
                        root**2 - c4, np.nan)


def _grid_coefficients(values, validity, offsets, lengths, rows, width, bad):
    shaped = rows[lengths[rows] == width]
    positions = offsets[shaped, None] + np.arange(width)
    finite = (validity[positions] & np.isfinite(values[positions])).all(axis=1)
    bad["deep_grid_invalid"] += len(rows) - int(finite.sum())
    return shaped[finite], values[positions[finite]]


def _deep_secondary_tdf_grid(array, stats, bad):
    """Check leading and trailing absolute indices of each calibrated mobility list."""
    array = _arr(array)
    if not pa.types.is_struct(array.type):
        return
    curies = np.asarray(array.field("grid_type").fill_null("").to_pylist(), dtype=object)
    rows = np.flatnonzero(~array.is_null().to_numpy(zero_copy_only=False) & (curies == TDF_MOBILITY_GRID))
    if not len(rows):
        return
    values, valid, parent, lens, absent = _list_parts(array.field("indices"))
    ok = ~absent & (lens > 0)
    if (~valid).any():
        ok[np.unique(parent[~valid])] = False
    usable = rows[ok[rows]]
    bad["deep_grid_invalid"] += len(rows) - len(usable)
    params, valid_params, _, plens, _ = _list_parts(array.field("parameters"))
    poff = np.r_[0, np.cumsum(plens)]
    usable, coefficients = _grid_coefficients(params, valid_params, poff, plens, usable, 4, bad)
    offset = np.r_[0, np.cumsum(lens)]
    first, last = values[offset[usable]], values[offset[usable + 1] - 1]
    endpoints = [_tdf_grid_values(coefficients, idx, TDF_MOBILITY_GRID) for idx in (first, last)]
    valid = np.isfinite(endpoints[0]) & np.isfinite(endpoints[1])
    bad["deep_grid_invalid"] += int((~valid).sum())
    stats["tdf_secondary_mobility_endpoint_chunks"] += int(valid.sum())


def _deep_grid(a, rows, start, end, L, n, prefixes, info, bad, unchecked):
    """Validate open grids and endpoints of calibrated timsTOF grids."""
    a = _arr(a)
    vals, valid, parent, lens, absent = _list_parts(a.field("indices"))
    ok = ~a.is_null().to_numpy(zero_copy_only=False) & ~absent & (lens > 0)
    if (~valid).any():
        ok[np.unique(parent[~valid])] = False
    offs = np.r_[0, np.cumsum(lens)]
    cum = np.cumsum(vals.astype(np.int64))  # exact: integer deltas, restarted per row below
    absidx = cum - np.r_[0, cum][offs[:-1]][parent]
    if len(absidx):
        ok[np.unique(parent[absidx > 0xFFFFFFFF])] = False
    bad["deep_grid_invalid"] += int((~ok[rows]).sum())
    rows = rows[ok[rows]]
    L[rows] = lens[rows]
    gt = np.asarray(a.field("grid_type").fill_null("").to_pylist(), dtype=object)
    pv, pvalid, _, plens, _ = _list_parts(a.field("parameters"))
    poffs = np.r_[0, np.cumsum(plens)]
    for curie, c in Counter(gt[rows].tolist()).items():
        m = CURIE.match(curie)
        if m:
            prefixes[m.group(1)] += c
        info[f"grid_type:{curie}"] += c
    for term, width in ((TDF_MZ_GRID, 7), (TDF_MOBILITY_GRID, 4)):
        selected = rows[gt[rows] == term]
        selected, params = _grid_coefficients(pv, pvalid, poffs, plens, selected, width, bad)
        if not len(selected):
            continue
        first = absidx[offs[selected]].astype(np.float64)
        last = absidx[offs[selected + 1] - 1].astype(np.float64)
        left, right = (_tdf_grid_values(params, q, term) for q in (first, last))
        finite = np.isfinite(left) & np.isfinite(right)
        bad["deep_grid_invalid"] += int((~finite).sum())
        bad["deep_order"] += int((finite & (right < left)).sum())
        for name, actual, bound in (
            ("deep_start", left, start[selected]),
            ("deep_end", right, end[selected]),
        ):
            # Allow round-off in stored Float32 bounds, without slipping to a grid step.
            scale = np.maximum(1, np.maximum(np.abs(actual), np.abs(bound)))
            close = np.abs(actual - bound) <= 1e-6 * scale
            bad[name] += int((finite & ~close).sum())
            if finite.any():
                metric = "tdf_grid_max_edge_error"
                info[metric] = max(info[metric], float(np.max(np.abs(actual[finite] - bound[finite]))))
        info[f"tdf_grid_endpoint_chunks:{term}"] += int(finite.sum())
    rows = rows[~np.isin(gt[rows], [TDF_MZ_GRID, TDF_MOBILITY_GRID])]
    open_model = np.isin(gt[rows], [GRID_LINEAR, GRID_SQRT]) & (plens[rows] >= 2) & (plens[rows] <= 3)
    for curie, c in Counter(gt[rows[~open_model]].tolist()).items():
        unchecked(f"grid_model_unknown:{curie}", c)  # length verified, values not
    rows = rows[open_model]
    if not len(rows):
        return
    coef = np.zeros((4, n))
    coef[0, rows] = pv[poffs[rows]]
    coef[1, rows] = pv[poffs[rows] + 1]
    coef[2, rows] = np.where(plens[rows] == 3, pv[np.minimum(poffs[rows] + 2, len(pv) - 1)], 1.0)
    coef[3, rows] = gt[rows] == GRID_SQRT
    sel = np.zeros(n, bool)
    sel[rows] = True
    sel = sel[parent]
    p, i = parent[sel], absidx[sel].astype(np.float64)
    # chunked-layout.md: linear (a + b i) / s; square root: sqrt(v s) = a + b i
    lin = coef[0, p] + coef[1, p] * i
    dec = np.where(coef[3, p] > 0, lin * lin, lin) / coef[2, p]
    # lossy by design: allow one grid step at the chunk's first index, at least 1e-6 relative
    i0 = absidx[offs[rows]].astype(np.float64)
    l0, l1 = coef[0, rows] + coef[1, rows] * i0, coef[0, rows] + coef[1, rows] * (i0 + 1)
    step = np.abs(np.where(coef[3, rows] > 0, l1 * l1 - l0 * l0, l1 - l0) / coef[2, rows])
    tol = np.zeros(n)
    tol[rows] = np.maximum(step, 1e-6 * np.maximum(np.abs(start[rows]), np.abs(end[rows])))
    _check_decoded(dec, np.ones(len(dec), bool), p, rows, start, end, tol, bad)
    first, last = np.r_[True, p[1:] != p[:-1]], np.r_[p[1:] != p[:-1], True]
    info["grid_rows_decoded"] += len(rows)
    info["grid_max_edge_error"] = max(info["grid_max_edge_error"], float(max(
        np.abs(dec[first] - start[p[first]]).max(), np.abs(dec[last] - end[p[last]]).max())))


def deep_signal(pf, f, ent, prefix, entries, ctx, prefixes, rep):
    """Returns ({entity: decoded points}, {entities whose count is unknown}), or None when
    --deep-max-chunks stopped early (the shallow full-scan count then stays in force)."""
    name, max_rows = f["name"], ctx["deep_max_chunks"]
    info = ctx["deep"].setdefault(name, Counter())
    root = pf.schema_arrow.field(prefix).type
    by_bf = defaultdict(list)
    for e in entries:
        by_bf[e["buffer_format"]].append(e)
    main = by_bf["chunk_values"][0]
    main_tx, groups = defaultdict(list), defaultdict(list)
    for e in by_bf["chunk_transform"]:
        if _identity(e) == _identity(main):
            main_tx[e.get("transform")].append(e["path"])
        else:
            groups[_identity(e)].append((e["path"], e.get("transform")))
    for e in by_bf["chunk_secondary"]:
        groups[_identity(e)].append((e["path"], e.get("transform")))
    for tx, paths in main_tx.items():
        if len(paths) > 1:
            rep.error("deep_main_transform_duplicate", name, f"{len(paths)} main-axis {tx} columns {paths}")
    info["secondary_arrays"] = len(groups)
    info["secondary_columns"] = sum(map(len, groups.values()))
    idx_path = f"{prefix}.{ent}_index"
    cs, ce, cenc = (by_bf[k][0]["path"] for k in ("chunk_start", "chunk_end", "chunk_encoding"))
    cols = list(dict.fromkeys([idx_path, cs, ce, cenc, main["path"]] + [p for ps in main_tx.values() for p in ps]
                              + [p for ms in groups.values() for p, _ in ms]))
    bits = _float_bits(root.field(main["path"].split(".", 1)[1]).type)
    counts, unknown_ent, bad, carry = Counter(), set(), Counter(), {}
    seen = 0
    first_mismatch = None

    def unchecked(reason, k):
        if k:
            rep.counts[f"deep_unchecked:{reason}"] += int(k)
            info[f"unchecked:{reason}"] += int(k)

    for b in _scan(pf, cols, DEEP_BATCH):
        if max_rows is not None:
            if seen >= max_rows:
                break
            b = b.slice(0, max_rows - seen)
        n = b.num_rows
        if not n:
            continue
        iv = _field(b, idx_path).fill_null(0).to_numpy(zero_copy_only=False).astype(np.uint64)
        start = _field(b, cs).cast(pa.float64()).fill_null(np.nan).to_numpy(zero_copy_only=False)
        end = _field(b, ce).cast(pa.float64()).fill_null(np.nan).to_numpy(zero_copy_only=False)
        if np.isnan(start).any() or np.isnan(end).any():
            rep.error("deep_bounds_null", name, f"{int(np.isnan(start).sum() + np.isnan(end).sum())} null/NaN chunk bounds")
        ea = _arr(_field(b, cenc))
        if ea.null_count:
            rep.error("deep_encoding_null", name, f"{ea.null_count} rows without chunk_encoding (signal-data.md: always a string)")
        enc = np.asarray(ea.fill_null("").to_pylist(), dtype=object)
        for curie, c in Counter(enc.tolist()).items():
            info[f"encoding:{curie}"] += c
            m = CURIE.match(curie)
            if m:
                prefixes[m.group(1)] += c  # CURIEs inside Parquet values need cv_list too
            elif curie:
                rep.error("deep_encoding_curie", name, f"chunk_encoding {curie!r} is not a CURIE")
        span = np.maximum(np.maximum(np.abs(start), np.abs(end)), 1.0)
        L = np.full(n, -1, np.int64)  # decoded main-axis length, -1 = unknown
        mv, mvalid, mp, mlens, _ = _list_parts(_field(b, main["path"]))
        bd = (enc == BASIC) | (enc == DELTA)
        if (~bd & (mlens > 0)).any():
            rep.warn("deep_values_not_empty", name, f"{int((~bd & (mlens > 0)).sum())} transform-encoded rows with non-empty {main['path']} (chunked-layout.md should be empty)")
        rownull = np.bincount(mp[~mvalid], minlength=n) > 0
        zero_tol = np.zeros(n)
        # basic / delta without nulls: vectorized. The start point is excluded from the values.
        for code in (BASIC, DELTA):
            rows = np.flatnonzero((enc == code) & ~rownull)
            if not len(rows):
                continue
            L[rows] = mlens[rows] + 1
            s = (enc[mp] == code) & ~rownull[mp]
            p, v = mp[s], mv[s].astype(np.float64)
            if code == BASIC:
                o = np.argsort(np.r_[rows, p], kind="stable")
                _check_decoded(np.r_[start[rows], v][o], np.ones(len(o), bool), np.r_[rows, p][o],
                               rows, start, end, zero_tol, bad)
            else:
                # nondecreasing <=> no negative delta; start + sum == end within the rounding bound
                # of encoding plus sequential decoding, 2 (L + 1) eps max|x|
                bad["deep_order"] += int((v < 0).sum())
                err = np.abs(start[rows] + np.bincount(p, weights=v, minlength=n)[rows] - end[rows])
                bad["deep_end"] += int((err > 2 * (L[rows] + 1) * EPS[bits] * span[rows]).sum())
                info["delta_max_end_error"] = max(info["delta_max_end_error"], float(err.max()))
        # basic / delta with null marking: the spec's reference decoder, row by row
        rows = np.flatnonzero(bd & rownull)
        if len(rows):
            info["chunks_null_marked"] += len(rows)
            ml = _arr(_field(b, main["path"]))
            dv, dp = [], []
            for r in rows:
                data = ml[int(r)].as_py() or []
                dec = _spec_delta_decode(data, float(start[r])) if enc[r] == DELTA else [float(start[r])] + data
                L[r] = len(dec)
                dv += [np.nan if x is None else x for x in dec]
                dp += [r] * len(dec)
            dv, dp = np.asarray(dv, float), np.asarray(dp, np.int64)
            ok = ~np.isnan(dv)
            bad["deep_null_run"] += _null_runs(ok, dp)
            tol = np.where(bd & rownull, 2 * (L + 1) * EPS[bits] * span, 0.0)
            _check_decoded(dv, ok, dp, rows, start, end, tol, bad)
        # Numpress linear: the axis is the MS:1002312 transform column; the start is included
        rows = np.flatnonzero(enc == NP_LINEAR)
        if len(rows):
            if not main_tx.get(NP_LINEAR):
                rep.error("deep_transform_missing", name, f"{len(rows)} MS:1002312 rows but no chunk_transform MS:1002312 with the chunk_values identity")
            elif pynumpress is None:
                unchecked("numpress_decoder_unavailable", len(rows))
            else:
                ta = _field(b, main_tx[NP_LINEAR][0])
                present = _carrier(ta, None, n, bad)[1]
                bad["deep_transform_empty"] += int((~present[rows]).sum())
                kept = []
                _numpress_rows(ta, rows[present[rows]], _np_linear, L, bad, kept)
                if kept:
                    tol = np.zeros(n)
                    for r, dec, fp in kept:
                        tol[r] = 1.0 / fp if fp > 0 else np.inf  # one fixed-point quantum
                    done = np.array([k[0] for k in kept])
                    _check_decoded(np.concatenate([k[1] for k in kept]), np.ones(sum(len(k[1]) for k in kept), bool),
                                   np.concatenate([np.full(len(k[1]), k[0]) for k in kept]), done, start, end, tol, bad)
                    info["numpress_rows_decoded"] += len(kept)
        # grid: the axis is the MS:1003826 transform struct; first index absolute, then deltas
        rows = np.flatnonzero(enc == GRID)
        if len(rows):
            if not main_tx.get(GRID):
                rep.error("deep_transform_missing", name, f"{len(rows)} MS:1003826 rows but no chunk_transform MS:1003826 with the chunk_values identity")
            else:
                _deep_grid(_field(b, main_tx[GRID][0]), rows, start, end, L, n, prefixes, info, bad, unchecked)
        for curie, c in Counter(enc[~np.isin(enc, MAIN_ENCODINGS)].tolist()).items():
            unchecked(f"encoding_unknown:{curie or 'null'}", c)  # unrecognized CV terms are ignored
        for tx, ps in main_tx.items():  # alternatives not selected by chunk_encoding should be empty
            for p in ps:
                stray = _carrier(_field(b, p), None, n, bad)[1] & (enc != tx)
                if stray.any():
                    rep.warn("deep_alternative_not_empty", name, f"{int(stray.sum())} rows with non-empty {p} not selected by chunk_encoding")
        info["chunks"] += n
        info["chunks_main_decoded"] += int((L >= 0).sum())
        # parallel arrays, one identity group at a time
        u, inv = np.unique(iv, return_inverse=True)
        rows_per_ent = np.bincount(inv)
        for gkey, members in groups.items():
            glen = np.full(n, -1, np.int64)
            carriers = np.zeros(n, np.int64)
            has = np.zeros(n, bool)
            for p, tx in members:
                array = _field(b, p)
                lens, present, unknown = _carrier(array, tx, n, bad)
                if tx == GRID:
                    _deep_secondary_tdf_grid(array, info, bad)
                if tx and not (tx in (NP_SLOF, GRID) or (tx in (NP_LINEAR, NP_PIC) and pynumpress)):
                    unchecked(f"{'decoder_unavailable' if tx in (NP_LINEAR, NP_PIC) else 'transform_unknown'}:{tx}", int(unknown.sum()))
                carriers += present
                has |= present
                known = present & ~unknown & (lens >= 0)
                bad["deep_alternative_length"] += int((known & (glen >= 0) & (glen != lens)).sum())
                glen = np.where(known & (glen < 0), lens, glen)
                if not tx:
                    info["secondary_null_values"] += _arr(_field(b, p)).flatten().null_count
            if (carriers > 1).any():
                rep.warn("deep_alternative_duplicate", name, f"{int((carriers > 1).sum())} rows carry {gkey[1]!r} in more than one column (chunked-layout.md SHOULD one)")
            check = (glen >= 0) & (L >= 0)
            mism = check & (glen != L)
            info["parallel_lengths_checked"] += int(check.sum())
            unchecked("main_axis_unknown", int((has & (L < 0)).sum()))
            unchecked("secondary_unknown", int((has & (glen < 0) & (L >= 0)).sum()))
            if mism.any():
                bad["deep_length"] += int(mism.sum())
                r = int(np.flatnonzero(mism)[0])
                first_mismatch = first_mismatch or (gkey[1], seen + r, int(iv[r]), int(glen[r]), int(L[r]))
            # present in some chunks of an entity and absent in others -> not parallel to the axis
            pres = np.bincount(inv, weights=has).astype(np.int64)
            tot = rows_per_ent.copy()
            if gkey in carry and carry[gkey][0] == u[0]:
                pres[0] += carry[gkey][1]
                tot[0] += carry[gkey][2]
            bad["deep_partial_array"] += int(((pres[:-1] > 0) & (pres[:-1] < tot[:-1])).sum())
            carry[gkey] = (u[-1], int(pres[-1]), int(tot[-1]))
        counts.update(dict(zip(u.tolist(), np.bincount(inv, weights=np.maximum(L, 0)).astype(np.int64).tolist())))
        unknown_ent.update(np.unique(iv[L < 0]).tolist())
        seen += n
    bad["deep_partial_array"] += sum(0 < p < t for _, p, t in carry.values())
    if max_rows is not None:
        unchecked("sample_limit", pf.metadata.num_rows - seen)
    if bad["deep_length"]:
        arr, r, e, have, want = first_mismatch
        rep.error("deep_parallel_length", name, f"{bad['deep_length']} chunks where an array's decoded length differs from the main axis "
                  f"(first: {arr!r}, row {r}, {ent}_index {e}: {have} vs {want})")
    for code, msg in DEEP_ERRORS.items():
        if bad[code]:
            rep.error(code, name, f"{bad[code]} {msg}")
    for k, v in bad.items():
        rep.counts[f"deep:{k}"] += v
    rep.counts["deep_chunks_audited"] += seen
    if seen < pf.metadata.num_rows:
        return None
    unchecked("entity_count_unknown", len(unknown_ent))
    return counts, unknown_ent


def deep_summary(ctx, rep):
    unchecked = sum(v for k, v in rep.counts.items() if k.startswith("deep_unchecked:"))
    errors = sum(v for k, v in rep.counts.items() if k.startswith("error:deep_") or k == "error:checker_exception")
    files = {k: dict(sorted(v.items())) for k, v in ctx["deep"].items()}
    status = "fail" if errors else "incomplete" if unchecked else "pass" if files else "not_applicable"
    return {"status": status, "unchecked_items": unchecked, "files": files,
            "numpress_decoder": f"pynumpress {getattr(pynumpress, '__version__', '')}".strip() if pynumpress else None}


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--spec", required=True, help="pinned mzPeak specification checkout")
    ap.add_argument("--json", help="write the machine-readable report here")
    ap.add_argument("--obo", action="append", default=[], metavar="PATH",
                    help="local ontology snapshot for signal CURIE validation (repeatable)")
    ap.add_argument("--deep-signal", action="store_true",
                    help="decode every chunk and verify parallel array lengths and main-axis bounds")
    ap.add_argument("--deep-max-chunks", type=int, metavar="N",
                    help="with --deep-signal: audit only the first N chunk rows per file (rest: unchecked)")
    ap.add_argument("archives", nargs="+", metavar="ARCHIVE")
    a = ap.parse_args(argv)
    if a.deep_max_chunks is not None and (not a.deep_signal or a.deep_max_chunks < 0):
        ap.error("--deep-max-chunks needs --deep-signal and N >= 0")
    spec = Spec(a.spec)
    try:
        ontology = SignalOntology(a.obo) if a.obo else None
    except (OSError, UnicodeError) as e:
        ap.error(f"cannot load ontology: {e}")
    out = {"spec": str(Path(a.spec).resolve()), "spec_refs_checked": spec.n_refs,
           "spec_ref_errors": spec.ref_errors, "archives": []}
    if a.obo:
        out["obo"] = [str(Path(path).resolve()) for path in a.obo]
    # a spec whose $refs don't resolve can't validate anything: report and stop
    for p in ([] if spec.ref_errors else a.archives):
        out["archives"].append(check_archive(p, spec, ontology, a.deep_signal, a.deep_max_chunks))
    out["ok"] = not spec.ref_errors and all(r["ok"] for r in out["archives"])
    for r in out["archives"]:
        verdict = "PASS" if r["ok"] else "FAIL" if r["n_errors"] else "INCOMPLETE"
        deep = r.get("deep_signal")
        extra = f" deep={deep['status']} unchecked_items={deep['unchecked_items']}" if deep else ""
        print(f"{verdict} {r['archive']}  errors={r['n_errors']} warnings={r['n_warnings']}{extra}")
        if deep:
            for k, v in sorted(r["counts"].items()):
                if k.startswith("deep_unchecked:"):
                    print(f"  U {k[len('deep_unchecked:'):]}: {v}")
        for e in r["errors"]:
            print(f"  E {e['code']} [{e['member']}] {e['message']}")
    for e in spec.ref_errors:
        print(f"  SPEC {e}")
    if a.json:
        Path(a.json).write_text(json.dumps(out, indent=2, default=str))
    if spec.ref_errors:
        return 2
    if out["ok"]:
        return 0
    return 1 if any(r["n_errors"] for r in out["archives"]) else 3


if __name__ == "__main__":
    sys.exit(main())
