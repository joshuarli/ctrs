import json
from pathlib import Path
import sys

from diagnostics import registry_variant_pilot, w8_under_pull
import reporting
import resource_cycles
import w8_benchmark


directory = Path(sys.argv[1])
plan = json.loads((directory / 'plan.json').read_text())
status = json.loads((directory / 'status.json').read_text())
records, issues = reporting.load_records([directory / 'trials.jsonl'])
if issues or (status['completed_records'], status['planned_records']) != (20, 20):
    raise RuntimeError(f'incomplete or unreadable cohort: {status} {issues}')
if len(records) != 20 or not plan['under_load']:
    raise ValueError('expected a complete W8 concurrent-load cohort')

replayed = []
identities = {}
for index, record in enumerate(records, 1):
    engine = record['engine']
    trial = directory / 'trials' / f'{index:03d}-{engine}-W8-warm'
    result = json.loads((trial / 'result.json').read_text())
    resources = result['resources']
    if (record['validation_errors'] or not record['measurement_valid'] or result['errors']
            or not result['deployment']['correctness']
            or not all(value['status'] == 'complete' and not value.get('measurement_error')
                       for value in result['phase_status'].values())
            or any(json.loads((trial / f'{boundary}-orbstack-inventory.json').read_text())
                   for boundary in ('before', 'after'))):
        raise ValueError(f'{trial.name}: rejected or incomplete work/host receipts')
    budget = record['resources']['engine']
    identity = (w8_benchmark._warm_identity(result, allow_vm_rotation=engine == 'ctrs'
                                            and plan['resource_lane'] == 'installed-default'),
                budget['ncpu'], budget['mem_total_bytes'], record['engine_server_version'])
    if identities.setdefault(engine, identity) != identity:
        raise ValueError(f'{trial.name}: mixed engine identity or resource budget')
    completions = [json.loads(line) for line in (trial / 'completions.jsonl').read_text().splitlines()]
    stored_items = json.loads((trial / 'under-pull-items.json').read_text())
    client = json.loads((trial / 'client-result.json').read_text())
    w8_under_pull.verify_payload(stored_items, client, completions)
    w8_under_pull.require_coverage(result['under_pull_intervals'], completions)
    registry_variant_pilot.require_layers_transferred(record['paired_inputs']['receipt']['layers'],
        [transfer for pull in result['pulls'] for transfer in pull['transfers']])
    if record['correctness']['ok']:
        continue
    failed_phases = {name: cell for name, cell in resources['phase_summaries'].items()
                     if cell['status'] != 'ok'}
    if not failed_phases or any(
            not cell['errors'] or any(not error.startswith('counter decreased: ') for error in cell['errors'])
            for cell in failed_phases.values()):
        raise ValueError(f'{trial.name}: resource failure other than a counter-order rejection')
    samples = [json.loads(line) for line in (trial / 'resources.jsonl').read_text().splitlines()]
    for name, original in failed_phases.items():
        summary = resource_cycles.phase_summary(resources['ownership'], resources['phases'][name], samples)
        if summary['status'] != 'ok' or summary['interior_sample_count'] >= original['interior_sample_count']:
            raise ValueError(f'{trial.name}: corrected ordering did not explain phase {name}')
        resources['phase_summaries'][name] = summary
    resources['status'] = 'ok'
    record['resources'].update(w8_benchmark.resource_metrics(result))
    record['resources']['detail'] = resources
    record['correctness'] = {'ok': True, 'checks': {'workload': True, 'resources': True}}
    record['metrics']['pull_to_health_s'] = result['pull_to_health_s']
    record['metrics'].update(w8_benchmark.completion_metrics(trial, result['under_pull_intervals']))
    replayed.append({'trial': trial.name, 'replayed_phases': list(failed_phases)})

report = reporting.analyze(records)
if len(report['cohorts']) != 1 or report['cohorts'][0]['valid_pairs'] != 10:
    raise ValueError(f'replayed evidence still rejected: {report}')
print(json.dumps({'source': str(directory), 'qualification_eligible': False,
                  'replayed': replayed, 'report': report}, indent=2))
