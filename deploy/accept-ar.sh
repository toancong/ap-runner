#!/usr/bin/env bash
# Optional operator tooling. The Runner never depends on this script.
set -u
umask 077
apply=false
online=false
integrate=false
tests=false
binary=""
source_dir=""
source_sha=""
profile=""
driver=""
mode=""
model=""
register_alias=""
controller_url=""
capacity=""
grant_alias=""
grant_model=""
state=/var/lib/ap-runner
service=ap-runner-native.service
service_user=ap-runner
wait_seconds=60
usage() {
    cat <<'EOF'
Usage: accept-ar.sh [--check-only | --apply] [options]
  --binary PATH             installed binary (otherwise discover native binary)
  --state PATH              read-only diagnostics for alternate private state
  --source-dir DIR          reviewed source checkout for build/integration/tests
  --source SHA              expected full source commit (optional with existing binary)
  --profile NAME            selected already integrated or new provider profile
  --driver NAME             provider driver (otherwise discover)
  --mode MODE               cli_agent or api_inference
  --integrate               integrate a user-installed CLI using existing setup helper
  --online                  explicitly allow Internet for a new profile and probe it
  --live-model MODEL        exact optional, possibly billable Doctor challenge
  --register ALIAS          register a new independent controller (one-use token prompted)
  --url URL                 controller's v1 URL (otherwise register prompts)
  --capacity N              capacity for new alias (otherwise register prompts)
  --grant-alias ALIAS       explicitly configure selected profile and exact model on alias;
                            requires --profile, --driver and --grant-model; no wildcard
  --grant-model MODEL       exact model for a grant; independent from paid Doctor
  --wait N                  max seconds to observe capacity-aware heartbeat (default 60)
  --real-tests              run existing disposable Linux sandbox/lifecycle fixtures
  --help
Defaults to check-only. --apply prompts before privileged mutations and provider
login/live calls. No credentials appear in arguments or report. Repeat the same
command after resolving a blocker; checks observe actual state rather than a checkpoint.
EOF
}
bad() { printf '%s\n' "Invalid options. Run $0 --help." >&2; exit 2; }
while (($#)); do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --apply) apply=true ;;
        --check-only) apply=false ;;
        --online) online=true ;;
        --integrate) integrate=true ;;
        --real-tests) tests=true ;;
        --binary|--state|--source-dir|--source|--profile|--driver|--mode|--live-model|--register|--url|--capacity|--grant-alias|--grant-model|--wait)
            (($#>=2)) || bad
            case "$1" in
                --binary) binary=$2 ;; --state) state=$2 ;; --source-dir) source_dir=$2 ;; --source) source_sha=$2 ;;
                --profile) profile=$2 ;; --driver) driver=$2 ;; --mode) mode=$2 ;; --live-model) model=$2 ;;
                --register) register_alias=$2 ;; --url) controller_url=$2 ;; --capacity) capacity=$2 ;;
                --grant-alias) grant_alias=$2 ;; --grant-model) grant_model=$2 ;; --wait) wait_seconds=$2 ;;
            esac
            shift ;;
        *) bad ;;
    esac
    shift
done
for id in "$profile" "$driver" "$register_alias" "$grant_alias"; do
    [[ -z $id || $id =~ ^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$ ]] || bad
done
[[ -z $source_sha || $source_sha =~ ^[a-f0-9]{40}$ ]] || bad
[[ -z $mode || $mode == cli_agent || $mode == api_inference ]] || bad
[[ -z $capacity || ( $capacity =~ ^[1-9][0-9]{0,2}$ && $capacity -le 256 ) ]] || bad
[[ $wait_seconds =~ ^(0|[1-9][0-9]{0,2})$ && $wait_seconds -le 180 ]] || bad
[[ -z $model || ( $model != '*' && ${#model} -le 256 && ! $model =~ [[:cntrl:]] ) ]] || bad
[[ -n $register_alias || ( -z $controller_url && -z $capacity ) ]] || bad
[[ -z $grant_alias || ( -n $profile && -n $driver && -n $grant_model ) ]] || bad
explicit_profile=false
if [[ -n $profile || -n $driver || -n $model ]]; then explicit_profile=true; fi
[[ -z $grant_model || ( -n $grant_alias && $grant_model != '*' && ${#grant_model} -le 256 && ! $grant_model =~ [[:cntrl:]] ) ]] || bad
[[ $state == /* ]] || bad
if [[ $state != /var/lib/ap-runner ]] && "$apply"; then bad; fi
# Never put credentials in a controller URL or a log. Registration itself validates
# the supported transport boundary and URL path.
if [[ -n $controller_url ]]; then
    python3 - "$controller_url" <<'PY' || bad
import sys,urllib.parse
u=urllib.parse.urlsplit(sys.argv[1])
assert u.hostname and not any((u.username,u.password,u.query,u.fragment))
assert u.scheme=="https" or (u.scheme=="http" and u.hostname in ("localhost","127.0.0.1","::1"))
assert u.path.endswith("/runner/v1/")
PY
fi
[[ $(id -u) != 0 ]] || { echo "Run as the operator, not root (sudo is used only for selected operations)."; exit 2; }
# Keep generated reports OUT of the reviewed checkout so git cleanliness is
# unaffected when the operator launches the tracked script from source.
report_root="${XDG_STATE_HOME:-${HOME:-/tmp}/.local/state}/ap-runner/self-acceptance"
mkdir -p -- "$report_root" || exit 2
report_dir=$(mktemp -d "$report_root/ar-self-acceptance.XXXXXXXX") || exit 2
scratch=$(mktemp -d) || exit 2
fixture_dir=""
cleanup() {
    rm -rf -- "$scratch"
    if [[ -n $fixture_dir ]]; then
        # Only our own disposable fixture directory/files; never Runner state.
        sudo -n -u "$service_user" -- rm -f -- "$fixture_dir/records/evidence.json" 2>/dev/null || true
        rmdir -- "$fixture_dir/records" 2>/dev/null || true
        rm -f -- "$fixture_dir/managed-tests" "$fixture_dir/acceptance.py"
        rmdir -- "$fixture_dir" 2>/dev/null || true
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
log="$report_dir/report.log"
failures=0
blocked=0
report() {
    local state_name=$1
    shift
    printf '%s | %s\n' "$state_name" "$*" | tee -a "$log"
    case "$state_name" in
        FAIL) ((failures+=1)) ;;
        BLOCKED) ((blocked+=1)) ;;
    esac
}
ask() {
    local reply
    "$apply" && [[ -t 0 ]] || return 1
    read -r -p "$1 [y/N] " reply
    [[ $reply == [Yy] ]]
}
# Capture untrusted command output privately and discard at exit. Reports
# contain only fixed diagnostics and selectively parsed, non-secret evidence.
capture() { "$@" >"$scratch/out" 2>"$scratch/err"; }
ar() { sudo -n -u "$service_user" -- "$binary" "$@"; }
observe() {
    [[ -x $binary && -d $state ]] &&
        ar status --json --state "$state" >"$scratch/status" 2>"$scratch/err" &&
        python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); assert isinstance(d,dict) and isinstance(d.get("controllers"),list)' "$scratch/status" 2>/dev/null
}
get_status() {
    python3 - "$scratch/status" "$1" <<'PY'
import json,sys
d=json.load(open(sys.argv[1]))
v=d.get(sys.argv[2])
if type(v) in (int,str,bool):print(v)
PY
}
safe_host() {
    [[ $(uname -s) == Linux && $(uname -m) =~ ^(x86_64|aarch64)$ ]] &&
        [[ -r /etc/os-release ]] &&
        python3 -c 'import sys; d=dict(line.strip().split("=",1) for line in open("/etc/os-release") if "=" in line and not line.startswith("#")); assert (d.get("ID","").strip("\x22"),d.get("VERSION_CODENAME","").strip("\x22")) in {("ubuntu","noble"),("debian","bookworm"),("debian","trixie")}' >/dev/null 2>&1
}
host_ok=true
for cmd in python3 sudo systemctl sha256sum; do
    command -v "$cmd" >/dev/null || { report BLOCKED "Host dependency missing: $cmd"; host_ok=false; }
done
if [[ -n $source_dir ]] && ! command -v git >/dev/null; then report BLOCKED "Host dependency missing: git"; host_ok=false; fi
if "$host_ok" && safe_host; then
    report PASS "Host compatibility: supported Linux architecture/distribution and required operator tools"
else
    report BLOCKED "Host compatibility: use supported native Linux and install missing operator tools"
    host_ok=false
fi
if "$host_ok" && ! sudo -n true 2>/dev/null; then
    if ask "Authenticate sudo once for native setup/diagnostics"; then sudo -v || host_ok=false; else host_ok=false; fi
fi
if ! "$host_ok"; then
    report BLOCKED "Host privileges unavailable: run sudo -v; no host changes attempted"
    echo "Report: $log"; exit 2
fi
if [[ -z $binary ]]; then
    if [[ -x /opt/ap-runner/current/ap-runner ]]; then binary=/opt/ap-runner/current/ap-runner
    elif command -v ap-runner >/dev/null; then binary=$(command -v ap-runner)
    else binary=/usr/local/bin/ap-runner; fi
fi
[[ $binary == /* ]] || bad
if [[ -n $source_dir ]]; then
    source_dir=$(cd "$source_dir" 2>/dev/null && pwd) || bad
fi
clean_source() {
    local dirty head
    [[ -n $source_dir && -n $source_sha ]] || return 1
    head=$(git -C "$source_dir" rev-parse HEAD 2>/dev/null) || return 1
    dirty=$(git -C "$source_dir" status --porcelain 2>/dev/null) || return 1
    [[ $head == "$source_sha" && -z $dirty ]]
}
# Never build or install over an existing binary. Native updater owns drain,
# release attestation and atomic version switching.
if [[ -x $binary ]]; then
    if observe; then installed_sha=$(get_status build_commit)
    elif [[ ! -d $state ]] && "$binary" status --json --state "$scratch/identity-state" >"$scratch/status" 2>"$scratch/err"; then
        # A fresh approved installed binary can report its revision using
        # a disposable local state before managed setup creates service state.
        installed_sha=$(get_status build_commit 2>/dev/null || true)
    else installed_sha=""; fi
    if [[ -n $source_sha && $installed_sha != "$source_sha" ]]; then
        report BLOCKED "Binary: existing revision differs or is unknown; use the reviewed native updater, not overwrite"
        apply=false # never mutate an installation whose requested revision is not verified
    elif [[ $installed_sha =~ ^[a-f0-9]{40}$ ]]; then
        [[ -n $source_sha ]] || source_sha=$installed_sha
        report PASS "Binary: installed build $installed_sha; no rebuild or overwrite (digest $(sha256sum "$binary" | cut -d' ' -f1))"
    else
        report BLOCKED "Binary: installed executable preserved, embedded commit not verified; compare approved release digest"
        apply=false # unknown binary identity is diagnostic-only, not approval to mutate the host
    fi
else
    if clean_source && command -v cargo >/dev/null && command -v rustc >/dev/null; then
        if ask "Build the reviewed checkout with locked Cargo dependencies and install a new binary"; then
            if (cd "$source_dir" && RUNNER_BUILD_COMMIT="$source_sha" cargo build --release --locked --bin ap-runner) >"$scratch/out" 2>"$scratch/err" &&
                [[ ! -e $binary && ! -L $binary ]] &&
                capture sudo -n install -D -m 0755 "$source_dir/target/release/ap-runner" "$binary"; then
                report PASS "Binary: built reviewed commit $source_sha and installed without replacing a binary"
            else
                report FAIL "Binary build/install failed; review locked build locally and ensure destination absent"
            fi
        else report SKIPPED "Binary build/install not authorized"; fi
    else report BLOCKED "Binary absent: supply reviewed --source-dir and --source, with pinned Rust installed"; fi
fi
if [[ ! -x $binary ]]; then report BLOCKED "Runtime unavailable without native binary"; echo "Report: $log"; exit 2; fi
# Managed setup is the source of truth for packages, NsJail, runtime and users.
setup_present() {
    command -v nsjail >/dev/null && id "$service_user" >/dev/null 2>&1 &&
        sudo -n test -f /opt/ap-runner/managed-runtime/rootfs/.runner-managed-image &&
        systemctl cat "$service" >/dev/null 2>&1
}
if setup_present; then
    report PASS "Managed runtime: NsJail, published image, service account and unit present (Doctor checks actual execution)"
elif systemctl is-active --quiet "$service"; then
    report BLOCKED "Managed setup incomplete while service active; drain/review native updater before changes"
elif ask "Run native setup for dependencies, NsJail, signed runtime, service user and unit"; then
    if capture sudo -n "$binary" setup && setup_present; then report PASS "Managed setup completed and installation present"
    else
        report FAIL "Managed setup failed; inspect the native setup diagnostics"
        grep -hoE '/opt/ap-runner/managed-runtime/bootstrap-logs/attempt-[A-Za-z0-9_-]+' "$scratch/out" "$scratch/err" | sort -u | while read -r path; do printf 'Bootstrap diagnostics: %s\n' "$path" | tee -a "$log"; done
    fi
else
    report BLOCKED "Managed setup absent; rerun with --apply"
fi
if setup_present; then
    if ! systemctl is-active --quiet "$service" && ask "Start native service (may admit already authorized jobs)"; then
        capture sudo -n "$binary" start || report FAIL "Native service start failed; inspect systemctl status and journal locally"
    fi
    if systemctl is-active --quiet "$service" && observe && [[ $(get_status daemon_running) == True ]]; then
        pid=$(get_status daemon_pid)
        actual=$(sudo -n readlink -f "/proc/$pid/exe" 2>/dev/null || true)
        if [[ -n $actual && $actual == "$(readlink -f "$binary")" ]]; then
            report PASS "Service: native systemd unit active and expected Runner daemon executable verified"
        else report BLOCKED "Service: active daemon executable differs or cannot be verified; select actual approved binary"; fi
    else report BLOCKED "Service/daemon not running; start explicitly with --apply"; fi
    if capture ar doctor --state "$state" && grep -Fq 'NsJail workspace read/write and host marker checks passed.' "$scratch/out"; then
        report PASS "Sandbox: default native Doctor verified private workspace and host marker"
    else report BLOCKED "Sandbox: default Doctor failed; check NsJail, namespace/AppArmor and native setup diagnostics"; fi
else
    report BLOCKED "Service and sandbox require managed setup"
fi
# Discover installed vendor executables from the OPERATOR's PATH, not sudo PATH.
# The disposable state path doesn't exist; discover reads no operator accounts.
if capture "$binary" discover --state "$scratch/not-created" &&
    python3 - "$scratch/out" <<'PY' >"$scratch/discovered"
import json,sys,re
d=json.load(open(sys.argv[1]))
assert isinstance(d,list)
for x in d:
    if x.get("installed") is True and isinstance(x.get("name"),str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}",x["name"]):print(x["name"])
PY
then
    cp "$scratch/out" "$scratch/discover.json"
    if [[ -s $scratch/discovered ]]; then
        report PASS "Vendor discovery: installed CLI names $(paste -sd, "$scratch/discovered") (not authentication)"
    else report SKIPPED "Vendor discovery: no installed CLI found; use vendor installation instructions if needed"; fi
else report FAIL "Vendor discovery failed; inspect runner discover locally"; fi
# Discover uniquely configured profile without hardcoding any provider names.
if observe; then
    selection=$(python3 - "$scratch/status" "$profile" "$driver" <<'PY'
import json,sys,re
d=json.load(open(sys.argv[1]))
p,r=sys.argv[2:]
rows=[x for x in d.get("integrated_profiles",[]) or [] if (not p or x.get("profile")==p) and (not r or x.get("driver")==r)]
if len(rows)==1 and all(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}",rows[0].get(k,"")) for k in ("profile","driver")):
    print(rows[0]["profile"],rows[0]["driver"])
PY
)
    if [[ -n $selection ]]; then read -r profile driver <<< "$selection"; fi
fi
if "$integrate"; then
    if [[ -z $profile || -z $driver ]]; then
        report BLOCKED "Provider integration: select --profile and --driver from discover"
    elif [[ -n ${selection:-} ]]; then
        report PASS "Provider integration: existing profile preserved; Doctor checks compatibility"
    elif ! clean_source || [[ ! -f $source_dir/deploy/managed_setup.py ]]; then
        report BLOCKED "Provider integration: use reviewed clean checkout (--source-dir and --source), or existing managed_setup.py release helper"
    else
        executable=$(python3 - "$scratch/discover.json" "$driver" <<'PY' 2>/dev/null
import json,sys
for x in json.load(open(sys.argv[1])):
    if x.get("name")==sys.argv[2] and x.get("installed") is True:print(x["executable"]);break
PY
)
        if [[ -z $executable || ! -x $executable ]]; then
            report BLOCKED "Provider integration: requested vendor CLI is not installed; install it using official instructions"
        elif ! ask "Integrate already-installed CLI in a new named profile (existing policies and accounts preserved)"; then
            report SKIPPED "Provider integration not authorized"
        else
            # Helper performs executable/layout/version validation; no own vendor installer.
            version=$("$executable" --version 2>"$scratch/err" || true)
            if [[ -z $version || ${#version} -gt 256 || $version =~ [[:cntrl:]] ]]; then
                report BLOCKED "Provider integration: vendor executable did not report a usable version"
            else
                options=()
                if "$online"; then options+=(--allow-internet); fi
                if capture sudo -n python3 -I "$source_dir/deploy/managed_setup.py" apply --profile "$profile" --cli "$driver" --binary "$executable" --cli-version "$version" "${options[@]}"; then
                    report PASS "Provider integration: managed_setup completed; no credentials copied"
                else report BLOCKED "Provider integration failed closed; check helper compatibility, host runtime and existing profile policy"; fi
            fi
        fi
    fi
elif [[ -n ${selection:-} ]]; then report PASS "Provider integration: existing managed profile selected"
else report SKIPPED "Provider integration: no unique profile selected; use --profile/--driver or request --integrate"; fi

# Use existing Doctor as the authority for auth/network/model verification.
if [[ -n $profile && -n $driver ]]; then
    if [[ -z $mode ]]; then
        if grep -Fxq "$driver" "$scratch/discovered" 2>/dev/null; then mode=cli_agent
        elif [[ -f $scratch/discover.json ]] && python3 - "$scratch/discover.json" "$driver" <<'PY' >/dev/null 2>&1
import json,sys
assert any(x.get("name")==sys.argv[2] for x in json.load(open(sys.argv[1])))
PY
        then mode=cli_agent
        else mode=api_inference; fi
    fi
    doctor_args=(doctor --state "$state" --profile "$profile" --driver "$driver" --mode "$mode")
    if "$online"; then doctor_args+=(--online); fi
    doctor_ok=false
    if capture ar "${doctor_args[@]}" &&
        grep -Fq 'NsJail workspace read/write and host marker checks passed.' "$scratch/out" &&
        { ! "$online" || grep -Fq 'HTTPS probe passed for the configured network route.' "$scratch/out"; }; then doctor_ok=true; fi
    if [[ $mode == cli_agent ]]; then
        if "$doctor_ok" && grep -Fq 'Authenticated locally; official account status verified' "$scratch/out"; then
            report PASS "Authentication: official local account verified; not live inference"
        elif grep -Eq "required account session|--action login|not authenticated|not logged in" "$scratch/out" "$scratch/err" && ask "Open official vendor login in private terminal"; then
            # No tee or report redirection; leave login interaction to vendor CLI.
            if ar cli-auth --state "$state" --profile "$profile" --driver "$driver" --action login </dev/tty >/dev/tty 2>/dev/tty &&
                capture ar "${doctor_args[@]}" &&
                grep -Fq 'Authenticated locally; official account status verified' "$scratch/out" &&
                grep -Fq 'NsJail workspace read/write and host marker checks passed.' "$scratch/out" &&
                { ! "$online" || grep -Fq 'HTTPS probe passed for the configured network route.' "$scratch/out"; }; then
                report PASS "Authentication: official login verified by Doctor"
                doctor_ok=true
            else report BLOCKED "Authentication not verified; inspect official login/Doctor locally"; doctor_ok=false; fi
        else report BLOCKED "Authentication not verified; use cli-auth login after checking profile"; fi
    elif "$doctor_ok" && grep -Eq 'Configured API profile: (local provider configuration valid|lease-scoped credential required)' "$scratch/out"; then
        report PASS "API configuration: local or lease-scoped profile observed; live authentication not inferred"
    else report BLOCKED "API profile not configured; use configure-provider and reviewed network policy"; fi
    if "$doctor_ok" && { [[ $mode == api_inference ]] || grep -Fq 'staged in-jail CLI version verified.' "$scratch/out"; }; then
        report PASS "Doctor: selected runtime/boundary compatible; requested network probe verified if enabled"
    else report BLOCKED "Doctor: profile incompatible or network/boundary unverified; revalidate staged CLI or inspect network policy"; fi
    if [[ -z $model ]]; then
        report SKIPPED "Live model: not requested; no quota spent"
    elif "$doctor_ok" && [[ $mode == cli_agent ]] && python3 - "$scratch/out" "$model" <<'PY' >/dev/null 2>&1
import json,sys
prefix="Previously verified native models for unchanged runtime: "
assert any(line.startswith(prefix) and sys.argv[2] in json.loads(line[len(prefix):]) for line in open(sys.argv[1]))
PY
    then report PASS "Live model: previous unchanged runtime/model verification reused"
    elif [[ $mode == api_inference ]] && grep -Fq 'Configured API profile: lease-scoped credential required.' "$scratch/out"; then
        report BLOCKED "Live API model requires controller-owned lease credentials; local paid challenge not possible"
    elif ! "$doctor_ok"; then
        report BLOCKED "Live model requested but selected profile Doctor is not ready"
    elif ask "Run exact possibly billable Doctor live model challenge"; then
        if capture ar "${doctor_args[@]}" --live-model "$model" &&
            grep -Eq 'Live workspace challenge passed\.|Authentication/connection and exact result verified\.' "$scratch/out"; then
            report PASS "Live model: exact provider challenge passed"
        else report FAIL "Live model challenge failed; inspect model access, native permissions and Doctor locally"; fi
    else report SKIPPED "Live model challenge not authorized or Doctor not ready"; fi
else
    if [[ -n $model ]] || "$online"; then
        report BLOCKED "Selected provider Doctor requested, but no unique profile selected; use --profile and --driver"
    else report SKIPPED "Authentication, selected provider Doctor and live model: no unique profile selected"; fi
fi
# Controller registration is optional, generic and strictly additive.
if [[ -n $register_alias ]]; then
    if ! observe; then report BLOCKED "Registration: Runner status unavailable"
    elif python3 - "$scratch/status" "$register_alias" 2>/dev/null <<'PY'
import json,sys
assert any(x.get("alias")==sys.argv[2] for x in json.load(open(sys.argv[1]))["controllers"])
PY
    then
        if [[ -n $controller_url ]] && ! sudo -n -u "$service_user" -- python3 -I -c 'import json,sys; assert json.load(open(sys.argv[1]))["controller_url"]==sys.argv[2]' "$state/binding-$register_alias.json" "$controller_url" 2>/dev/null; then
            report BLOCKED "Registration: existing alias URL mismatch; no replacement attempted"
        elif python3 - "$scratch/status" "$register_alias" "$capacity" 2>/dev/null <<'PYREG'
import json,sys
assert any(x.get("alias")==sys.argv[2] and x.get("registration")=="enrolled" and x.get("credential_state")=="refresh_not_expired" and (not sys.argv[3] or x.get("configured_capacity")==int(sys.argv[3])) for x in json.load(open(sys.argv[1]))["controllers"])
PYREG
        then report PASS "Registration: existing alias preserved; heartbeat inspected separately"
        else report BLOCKED "Registration: invalid/revoked/expired alias or capacity mismatch; no replacement attempted"; fi
    elif ask "Register new alias using official masked one-use token prompt"; then
        reg=(register --state "$state" --alias "$register_alias")
        [[ -z $controller_url ]] || reg+=(--url "$controller_url")
        [[ -z $capacity ]] || reg+=(--capacity "$capacity")
        if ar "${reg[@]}" </dev/tty >/dev/tty 2>/dev/tty && observe &&
            python3 - "$scratch/status" "$register_alias" 2>/dev/null <<'PYREG'
import json,sys
assert any(x.get("alias")==sys.argv[2] and x.get("registration")=="enrolled" for x in json.load(open(sys.argv[1]))["controllers"])
PYREG
        then
            report PASS "Registration: new alias enrolled (no grants added)"
        else report FAIL "Registration failed; inspect the private CLI output and obtain a new token if necessary"; fi
    else report SKIPPED "Registration not authorized"; fi
fi
grant_allowed() {
    python3 - "$scratch/status" "$grant_alias" "$profile" "$driver" "$grant_model" 2>/dev/null <<'PYGRANT'
import json,sys
alias,profile,driver,model=sys.argv[2:]
assert any(r.get("alias")==alias and isinstance(r.get("providers"),list) and any(p.get("authorized") is True and p.get("profile")==profile and p.get("driver")==driver and p.get("model_policy") in (model,"*") for p in r["providers"]) for r in json.load(open(sys.argv[1]))["controllers"])
PYGRANT
}
if [[ -n $grant_alias ]]; then
    # Do not turn an already-allowed inherited policy into an explicit policy.
    if ! observe; then report BLOCKED "Permissions: structured status unavailable"
    elif grant_allowed; then report PASS "Permissions: requested model already authorized; existing policy preserved"
    elif python3 - "$scratch/status" "$grant_alias" 2>/dev/null <<'PYGRANT'
import json,sys
assert any(r.get("alias")==sys.argv[2] and isinstance(r.get("providers"),list) for r in json.load(open(sys.argv[1]))["controllers"])
PYGRANT
    then
        if ask "Configure exact selected profile/model on alias (may switch inherited shared policy to explicit alias policy; review first)"; then
            if capture ar configure --state "$state" --alias "$grant_alias" --profile "$profile" --driver "$driver" --model "$grant_model" && observe && grant_allowed; then
                report PASS "Permissions: explicit alias configuration verified; no wildcard or credential changes"
            else report FAIL "Permissions: explicit configure not verified; inspect existing policy"; fi
        else report SKIPPED "Permissions: targeted configuration not authorized"; fi
    else report BLOCKED "Permissions: requested alias/policy unavailable"; fi
else report SKIPPED "Permissions: no grant changes requested; existing policies preserved"; fi
# Monitor every configured alias. No private binding, registration ID, model
# or raw status payload in report. Effective, advertised and actual executing
# capacity are distinct; legacy heartbeat does not prove multi-lease support.
if observe; then
    end=$((SECONDS + wait_seconds))
    while :; do
        if ! python3 - "$scratch/status" "$profile" "$driver" "$model" "$explicit_profile" "$grant_alias" "$grant_model" <<'PY' >"$scratch/capacity"
import json,sys,time,re
d=json.load(open(sys.argv[1]))
rows=d["controllers"]
if not rows:print("SKIPPED | Controller: no aliases enrolled")
for r in rows:
    alias=r.get("alias","unknown")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}",alias):alias="unknown"
    c,e,a,x=[r.get(k) for k in ("configured_capacity","effective_capacity","advertised_capacity","executing")]
    h=r.get("last_heartbeat_at")
    ready=(d.get("daemon_running") is True and r.get("registration")=="enrolled" and r.get("credential_state")=="refresh_not_expired" and r.get("connection")=="connected" and type(h)is int and 0<=time.time()-h<=180)
    caps=all(type(v)is int for v in (c,e,a)) and 0<a<=e<=c
    state="PASS" if ready and caps and c==e==a else "BLOCKED"
    limitation=r.get("capacity_limitation","unknown")
    if not isinstance(limitation,str) or not re.fullmatch(r"[a-z_]{1,64}",limitation):limitation="unknown"
    val=lambda v: v if type(v)is int else "unknown"
    p=r.get("providers")
    approved=sum(isinstance(v,dict) and v.get("authorized") is True for v in p) if isinstance(p,list) else "unknown"
    selection="not selected"
    selected_model=sys.argv[7] if alias==sys.argv[6] else sys.argv[4]
    if sys.argv[2] and sys.argv[3]:
        selection="unknown" if not isinstance(p,list) else str(any(
            isinstance(v,dict) and v.get("authorized") is True and v.get("profile")==sys.argv[2]
            and v.get("driver")==sys.argv[3] and (not selected_model or v.get("model_policy") in (selected_model,"*")) for v in p))
    print(f"{state} | Alias {alias}: capacity configured/effective/advertised {val(c)}/{val(e)}/{val(a)}, executing {val(x)}, approved profiles {approved}, selected profile/model authorized {selection}; {limitation}")
    if sys.argv[5]=="true" and (not sys.argv[6] or alias==sys.argv[6]) and selection in ("False","unknown"):
        print(f"BLOCKED | Alias {alias}: selected profile/model not authorized or authorization unknown; use reviewed configure policy")
    if r.get("connection")=="connected_legacy": print("BLOCKED | Legacy heartbeat is not capacity-aware; controller must accept current generic contract")
if len(rows)>1:
    running=sum(type(r.get("executing"))is int and r["executing"]>0 for r in rows)
    print(f"{'PASS' if running>1 else 'SKIPPED'} | Multi-controller execution: {running} aliases executing at this observation; not proof of maximum saturation")
PY
        then printf '%s
' 'BLOCKED | Controller capacity: status could not be parsed' >"$scratch/capacity"; break; fi
        if ! grep -q '^BLOCKED | Alias .*: capacity configured/' "$scratch/capacity" || ((SECONDS>=end)); then break; fi
        sleep 3
        observe || break
    done
    while IFS= read -r line; do
        status_word=${line%% | *}; detail=${line#* | }
        report "$status_word" "$detail"
    done <"$scratch/capacity"
else report BLOCKED "Controller capacity: structured status unavailable"; fi
# Reuse exact existing real Linux isolation/lifecycle fixtures. Do not run
# fixtures against an attended production host without explicit consent.
if "$tests"; then
    if ! setup_present; then report BLOCKED "Runtime fixtures: healthy managed setup required"
    elif ! clean_source; then report BLOCKED "Runtime fixtures: supply an exact reviewed clean source checkout"
    elif ask "Build and run existing real Linux disposable fixtures only on a suitable test host"; then
        if (cd "$source_dir" && cargo test --locked --lib --no-run --message-format=json) >"$scratch/build" 2>"$scratch/err"; then
            test_bin=$(python3 - "$scratch/build" <<'PY'
import json,sys
paths=[d["executable"] for d in map(json.loads,open(sys.argv[1])) if d.get("reason")=="compiler-artifact" and d.get("executable") and d.get("profile",{}).get("test")]
assert len(paths)==1
print(paths[0])
PY
)
            if [[ -x $test_bin ]]; then
                fixture_dir=$(mktemp -d /var/tmp/runner-self-test.XXXXXXXX)
                chmod 0755 "$fixture_dir"
                install -m 0755 "$test_bin" "$fixture_dir/managed-tests"
                install -m 0644 "$source_dir/deploy/acceptance.py" "$fixture_dir/acceptance.py"
                if capture sudo -n install -d -m 0700 -o "$service_user" "$fixture_dir/records"; then
                    cases=(security.workspace security.network-offline reliability.deadline reliability.cancel reliability.kernel-deadline reliability.crash)
                    case_args=()
                    for case in "${cases[@]}"; do case_args+=(--case "$case"); done
                    test_digest=$(sha256sum "$fixture_dir/managed-tests" | cut -d' ' -f1)
                    # Existing acceptance.py owns per-case deadlines, process group cleanup,
                    # exact Rust result validation and digested evidence. No duplicate test runner.
                    capture sudo -n -u "$service_user" -- python3 -I "$fixture_dir/acceptance.py" --source "$source_sha" --runner "$binary" --state "$state" --managed-tests "$fixture_dir/managed-tests" --managed-tests-sha256 "$test_digest" "${case_args[@]}" --output "$fixture_dir/records/evidence.json" || true
                    if capture sudo -n -u "$service_user" -- cat "$fixture_dir/records/evidence.json" &&
                        cp "$scratch/out" "$report_dir/runtime-evidence.json" &&
                        python3 - "$report_dir/runtime-evidence.json" "${cases[@]}" <<'PYCASES' >"$scratch/cases"
import json,sys
d=json.load(open(sys.argv[1]))
for case in sys.argv[2:]:
    value=d["cases"][case]["status"]
    print(f"{value if value in ('PASS','FAIL','BLOCKED') else 'BLOCKED'} | Existing real Linux fixture: {case}")
PYCASES
                    then
                        while IFS= read -r line; do report "${line%% | *}" "${line#* | }"; done <"$scratch/cases"
                        printf 'Real runtime evidence: %s/runtime-evidence.json
' "$report_dir" | tee -a "$log"
                    else report BLOCKED "Runtime fixtures: existing acceptance helper produced no verified evidence"; fi
                else report BLOCKED "Runtime fixtures: cannot create private service-owned evidence directory"; fi
            else report BLOCKED "Runtime fixtures: exact test executable could not be found"; fi
        else report FAIL "Runtime fixtures: locked test build failed"; fi
    else report SKIPPED "Runtime fixtures not authorized"; fi
else report SKIPPED "Runtime fixtures: run --real-tests with reviewed checkout on disposable host"; fi
printf '\nSummary: %s FAIL, %s BLOCKED. SKIPPED and optional live checks are not verified.\nReport: %s\n' "$failures" "$blocked" "$log" | tee -a "$log"
((failures==0 && blocked==0)) || exit 2
