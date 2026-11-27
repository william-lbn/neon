#!/usr/bin/env python3
"""准确PG17/18前缀上的真实LFC组件门；不是原Root/Guest/Host资格。"""
import argparse
import hashlib
import importlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--major',type=int,choices=(17,18),required=True)
    p.add_argument('--pg-prefix',type=Path,required=True)
    p.add_argument('--evidence',type=Path,required=True)
    p.add_argument('--expected-sha')
    p.add_argument('--suite',choices=('all','legacy','allocation','static'),default='all')
    a=p.parse_args();prefix=a.pg_prefix.resolve();output=a.evidence.resolve()
    binary=prefix/'bin/postgres';config=prefix/'bin/pg_config'
    if not binary.is_file() or not config.is_file():p.error('exact installed PG prefix is required')
    version=subprocess.check_output([binary,'--version'],text=True).strip()
    if not version.startswith(f'postgres (PostgreSQL) {a.major}.'):p.error('installed binary differs from explicit PG major')
    if a.expected_sha and (not re.fullmatch('[0-9a-f]{40}',a.expected_sha) or f'({a.expected_sha})' not in version):p.error('installed binary differs from canonical source lock')
    if output.exists() and any(output.iterdir()):p.error('evidence must be a new or empty dedicated directory')
    output.mkdir(parents=True,exist_ok=True)
    task=Path(__file__).resolve().parent.parent
    sys.path.insert(0,str(task/'pgxn/neon/tests'))
    os.environ[f'NEON_TEST_PG_PREFIX_{a.major}']=str(prefix)
    suites=[('legacy','lfc_pg_component',64),('allocation','lfc_allocation_component',16),('static','lfc_static_envelope_component',9)]
    records=[]
    with tempfile.TemporaryDirectory(prefix='dsga-lfc-components-') as tmp:
        work=Path(tmp);work.chmod(0o755)
        evidence=work/'evidence';evidence.mkdir()
        if os.geteuid()==0:os.chown(work,65534,65534)
        for name,module_name,minimum in suites:
            if a.suite!='all' and a.suite!=name:continue
            fixture=work/name;fixture.mkdir(mode=0o755)
            if os.geteuid()==0:os.chown(fixture,65534,65534)
            module=importlib.import_module(module_name)
            module.run(work,fixture,a.major)
            path=evidence/f'{fixture.name}-pg{a.major}.json'
            report=json.loads(path.read_text())
            if report.get('status')!='PASS' or len(report.get('checks',[]))<minimum:raise SystemExit('required native cases missing or failed: '+name)
            raw=path.read_bytes();(output/path.name).write_bytes(raw)
            records.append({'suite':name,'cases':len(report['checks']),'sha256':hashlib.sha256(raw).hexdigest()})
    if not records:raise SystemExit('zero required native component suites')
    result={'status':'PASS','major':a.major,'postgres_version':version,'postgres_sha256':hashlib.sha256(binary.read_bytes()).hexdigest(),'suites':records,'scope':'native original components; no Root/Guest/Host release certificate'}
    (output/'result.json').write_text(json.dumps(result,indent=2)+'\n');print(json.dumps(result),flush=True)

if __name__=='__main__':main()
