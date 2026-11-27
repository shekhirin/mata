"""E2E test registry, discovery, CLI parser, and strict PASS/FAIL runner."""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import importlib
import json
import os
from pathlib import Path
import shutil
import sys
import time
import traceback
from typing import Callable, Dict, Iterable, List, Optional, Sequence, Tuple


REPO_ROOT = Path(__file__).resolve().parent.parent.parent
E2E_ROOT = REPO_ROOT / "e2e"
OUTPUT_RUNS_ROOT = REPO_ROOT / "output" / "e2e" / "runs"
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))


@dataclasses.dataclass(frozen=True)
class E2ECaseMeta:
    case_id: str
    tier: int
    feature: str
    features: Tuple[str, ...]
    desc: str
    fn: Callable[["E2EContext"], None]
    module: str
    requires: Tuple[str, ...] = ()


def _has_metal() -> bool:
    # mata-metal compiles a stub off Apple targets; only macOS has a Metal device.
    return sys.platform == "darwin"


def _in_jj_workspace() -> bool:
    import subprocess

    try:
        out = subprocess.run(
            ["jj", "root"], cwd=REPO_ROOT, capture_output=True, text=True, timeout=30
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return out.returncode == 0 and Path(out.stdout.strip()) == REPO_ROOT


# Host capabilities a case may require; a case whose host lacks one is SKIPped, as
# scripts/check skips its Metal and jj-status steps on such hosts.
HOST_CAPABILITIES: Dict[str, Callable[[], bool]] = {
    "metal": _has_metal,
    "jj": _in_jj_workspace,
}


class E2EContext:
    """Isolated per-test execution context and artifact manager."""

    def __init__(self, case: E2ECaseMeta, run_dir: Path) -> None:
        self.case = case
        self.repo_root = REPO_ROOT
        self.e2e_root = E2E_ROOT
        self.run_dir = run_dir
        safe_id = case.case_id.replace("/", "_").replace(" ", "_")
        self.work_dir = run_dir / "cases" / safe_id
        self.work_dir.mkdir(parents=True, exist_ok=True)
        self.log_lines: List[str] = []

    def log(self, msg: str) -> None:
        self.log_lines.append(msg)

    def temp_path(self, name: str) -> Path:
        return self.work_dir / name

    def make_subdir(self, name: str) -> Path:
        sub = self.work_dir / name
        sub.mkdir(parents=True, exist_ok=True)
        return sub


_REGISTRY: List[E2ECaseMeta] = []
_REGISTERED_IDS: set = set()


def e2e_case(
    case_id: str,
    tier: int,
    feature: str,
    desc: str,
    features: Optional[Sequence[str]] = None,
    requires: Sequence[str] = (),
) -> Callable[[Callable[[E2EContext], None]], Callable[[E2EContext], None]]:
    """Decorator registering an opaque-box E2E test case."""
    unknown = [r for r in requires if r not in HOST_CAPABILITIES]
    if unknown:
        raise ValueError(f"unknown requirement(s) {unknown!r} for {case_id}")

    if tier not in (0, 1, 2, 3, 4):
        raise ValueError(f"invalid E2E tier {tier!r} for {case_id}; expected 0..4")
    if not case_id or not feature or not desc:
        raise ValueError("case_id, feature, and desc must be non-empty")

    all_features: Tuple[str, ...]
    if features:
        ordered = [feature]
        for item in features:
            if item not in ordered:
                ordered.append(item)
        all_features = tuple(ordered)
    else:
        all_features = (feature,)

    def decorator(fn: Callable[[E2EContext], None]) -> Callable[[E2EContext], None]:
        if case_id in _REGISTERED_IDS:
            raise ValueError(f"duplicate E2E case_id registered: {case_id}")
        meta = E2ECaseMeta(
            case_id=case_id,
            tier=tier,
            feature=feature,
            features=all_features,
            desc=desc,
            fn=fn,
            module=fn.__module__,
            requires=tuple(requires),
        )
        _REGISTERED_IDS.add(case_id)
        _REGISTRY.append(meta)
        setattr(fn, "_e2e_meta", meta)
        return fn

    return decorator


def clear_registry() -> None:
    _REGISTRY.clear()
    _REGISTERED_IDS.clear()


def _tier_module_names(tiers: Optional[Sequence[int]]) -> List[str]:
    tests_dir = E2E_ROOT / "tests"
    if not tests_dir.is_dir():
        return []
    files = sorted(p.name for p in tests_dir.glob("test_tier*.py") if p.is_file())
    if not tiers:
        return [f"e2e.tests.{name[:-3]}" for name in files]
    selected: List[str] = []
    for name in files:
        for t in tiers:
            if name.startswith(f"test_tier{t}"):
                mod = f"e2e.tests.{name[:-3]}"
                if mod not in selected:
                    selected.append(mod)
    return selected


def discover_cases(
    self_test: bool = False,
    tiers: Optional[Sequence[int]] = None,
) -> List[E2ECaseMeta]:
    """Import matching test modules and return registered cases in deterministic order."""
    clear_registry()
    if str(REPO_ROOT) not in sys.path:
        sys.path.insert(0, str(REPO_ROOT))

    if self_test:
        module_names = ["e2e.tests.test_self"]
    else:
        module_names = _tier_module_names(tiers)

    for mod_name in module_names:
        if mod_name in sys.modules:
            importlib.reload(sys.modules[mod_name])
        else:
            importlib.import_module(mod_name)

    return list(_REGISTRY)


def filter_cases(
    cases: Iterable[E2ECaseMeta],
    tiers: Optional[Sequence[int]] = None,
    feature: Optional[str] = None,
    substr: Optional[str] = None,
) -> List[E2ECaseMeta]:
    out: List[E2ECaseMeta] = []
    tier_set = set(tiers) if tiers else None
    feature_norm = feature.strip().lower() if feature else None
    substr_norm = substr.strip().lower() if substr else None

    for case in cases:
        if tier_set is not None and case.tier not in tier_set:
            continue
        if feature_norm is not None:
            feat_matches = any(f.lower() == feature_norm for f in case.features)
            if not feat_matches:
                continue
        if substr_norm is not None:
            haystack = " ".join(
                [case.case_id, case.feature, " ".join(case.features), case.desc]
            ).lower()
            if substr_norm not in haystack:
                continue
        out.append(case)
    return out


def _make_run_dir(prefix: str) -> Path:
    OUTPUT_RUNS_ROOT.mkdir(parents=True, exist_ok=True)
    ts = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    pid = os.getpid()
    run_id = f"{ts}_{pid}_{prefix}"
    run_dir = OUTPUT_RUNS_ROOT / run_id
    suffix = 0
    while run_dir.exists():
        suffix += 1
        run_dir = OUTPUT_RUNS_ROOT / f"{run_id}_{suffix}"
    run_dir.mkdir(parents=True, exist_ok=False)
    return run_dir


def run_cases(
    cases: Sequence[E2ECaseMeta],
    keep_output: bool = False,
    label: str = "e2e",
) -> int:
    """Execute selected cases sequentially. Returns 0 iff >= 1 ran and 0 failed."""
    if not cases:
        print("FAIL  no matching E2E test cases found (0 tests ran)", file=sys.stderr)
        return 2

    run_dir = _make_run_dir(label)
    log_path = run_dir / "run.log"
    passed = 0
    failed = 0
    skipped = 0
    capability_cache: Dict[str, bool] = {}
    results_json = []
    t_suite_start = time.monotonic()

    with log_path.open("w", encoding="utf-8") as log_file:
        for case in cases:
            ctx = E2EContext(case, run_dir)
            t0 = time.monotonic()
            err_text: Optional[str] = None
            missing = [
                r
                for r in case.requires
                if not capability_cache.setdefault(r, HOST_CAPABILITIES[r]())
            ]
            try:
                if missing:
                    status = "SKIP"
                    skipped += 1
                    ctx.log(f"host lacks {', '.join(missing)}")
                else:
                    case.fn(ctx)
                    status = "PASS"
                    passed += 1
            except BaseException as exc:
                if isinstance(exc, KeyboardInterrupt):
                    raise
                status = "FAIL"
                failed += 1
                err_text = traceback.format_exc()

            elapsed_ms = int(round((time.monotonic() - t0) * 1000.0))
            line = (
                f"{status:<5} {case.case_id:<14} "
                f"[tier={case.tier} feature={case.feature}] "
                f"({elapsed_ms} ms)  {case.desc}"
            )
            if status == "SKIP":
                line += f"  (host lacks {', '.join(missing)})"
            print(line, flush=True)
            log_file.write(line + "\n")
            if ctx.log_lines:
                for entry in ctx.log_lines:
                    log_file.write(f"      log: {entry}\n")
            if err_text is not None:
                indented = "\n".join(f"      | {ln}" for ln in err_text.rstrip().splitlines())
                print(indented, flush=True)
                log_file.write(indented + "\n")

            results_json.append(
                {
                    "case_id": case.case_id,
                    "tier": case.tier,
                    "feature": case.feature,
                    "features": list(case.features),
                    "status": status,
                    "elapsed_ms": elapsed_ms,
                    "error": err_text,
                }
            )

            # Remove per-case scratch dir on pass unless --keep-output is set.
            if status != "FAIL" and not keep_output and ctx.work_dir.exists():
                shutil.rmtree(ctx.work_dir, ignore_errors=True)

    total_ms = int(round((time.monotonic() - t_suite_start) * 1000.0))
    summary = {
        "run_dir": str(run_dir),
        "total": len(cases),
        "passed": passed,
        "failed": failed,
        "skipped": skipped,
        "elapsed_ms": total_ms,
        "results": results_json,
    }
    (run_dir / "summary.json").write_text(
        json.dumps(summary, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )

    if failed == 0 and not keep_output:
        cases_dir = run_dir / "cases"
        if cases_dir.exists():
            shutil.rmtree(cases_dir, ignore_errors=True)

    print(
        f"SUMMARY: {passed} passed, {failed} failed, {skipped} skipped, {total_ms} ms (run_dir={run_dir})",
        flush=True,
    )
    return 0 if (passed >= 1 and failed == 0) else 1


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="e2e/run",
        description="Mata opaque-box E2E test runner (Python 3.9+ stdlib).",
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--self-test",
        action="store_true",
        help="Run E2E harness self-tests (e2e/tests/test_self.py).",
    )
    mode.add_argument(
        "--tier",
        type=int,
        action="append",
        choices=[1, 2, 3, 4],
        help="Run a specific tier (1, 2, 3, or 4). Repeatable.",
    )
    mode.add_argument(
        "--all",
        action="store_true",
        help="Run Tiers 1, 2, 3, and 4 sequentially.",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="List discovered E2E test cases and exit.",
    )
    parser.add_argument(
        "--feature",
        type=str,
        default=None,
        help="Filter test cases by feature ID (e.g. R3.6).",
    )
    parser.add_argument(
        "--filter",
        dest="substr",
        type=str,
        default=None,
        help="Filter test cases by substring in ID, feature, or description.",
    )
    parser.add_argument(
        "--keep-output",
        action="store_true",
        help="Preserve per-case run artifacts in output/e2e/runs/<run_id>/.",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if not args.self_test and not args.tier and not args.all and not args.list:
        parser.print_help(sys.stderr)
        return 2

    tiers: Optional[List[int]] = None
    if args.tier:
        tiers = sorted(set(args.tier))
    elif args.all:
        tiers = [1, 2, 3, 4]

    cases = discover_cases(self_test=args.self_test, tiers=tiers)
    selected = filter_cases(
        cases,
        tiers=tiers if not args.self_test else None,
        feature=args.feature,
        substr=args.substr,
    )

    if args.list:
        for case in selected:
            feat_str = ",".join(case.features)
            print(f"{case.case_id}\ttier={case.tier}\tfeature={feat_str}\t{case.desc}")
        print(f"TOTAL: {len(selected)}")
        return 0 if len(selected) >= 1 else 2

    label = "self" if args.self_test else (
        "all" if args.all else f"tier{''.join(str(t) for t in (tiers or []))}"
    )
    return run_cases(selected, keep_output=args.keep_output, label=label)


if __name__ == "__main__":
    from e2e.lib.runner import main as _runner_main

    sys.exit(_runner_main())
