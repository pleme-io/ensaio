# visita — guest trials in an environment we do not own

`ensaio visita` runs a trial on borrowed ground (a shared staging tenant):
capture its natural state, change it only through declared reversible steps,
observe it through its own API, always put it back, and prove it is back with a
diff. Every read and write goes through a closed verb set
(`visita/command.rs`), from the operator's machine, against contexts the spec
names and the CLI allows. There is no `apply`; the one thing that creates is an
`:apply-manifest` fixture, which refuses if any of its objects already exists
and deletes exactly the objects it created.

```
ensaio visita validate|snapshot|diff|run <spec.visita.lisp> --allow-context <ctx>…
ensaio visita judge-rollout <samples.jsonl> [--baseline name=gen] [--expect-image p]
ensaio visita plan-delta <trunk-plan.json> <branch-plan.json> --expect 'address#/json/pointer'…
ensaio visita validate|snapshot|diff|run <spec> --target <name>… [--config f.yaml]… [--operator id] [--lease-ttl 2h] [--lease-namespace ns] [--lease-enabled false]
ensaio visita reap --target <name> | --context <ctx> [--run <id>] [--config f.yaml]…
ensaio visita extend --run <id> | --target <name> | --context <ctx>  --by <duration> | --until <rfc3339> [--allow-node-expiry] [--config f.yaml]…
```

## The loop, and which key carries each move

| move | what it means on borrowed ground | carried by |
|---|---|---|
| detect | read what the environment holds now, including other people's pins | `:natural-state` (`snapshot`) |
| absorb | take what is there as the baseline; never write over it | `:absorb #t` on an `annotate`/`patch` fixture; `plan-delta` for a Terraform leaf |
| occupy | add only keys nobody holds | fixtures with `:absorb #t` |
| augment | the change under trial | the remaining fixtures |
| control | stop and undo when the environment objects | `:guard`, `:branch-contains` |
| test | observe through the environment's own API | `:assertions`, `:steps` |
| restore | back to what detect read, proven by a diff | derived inverses, `:restore`, `restore-diff.json` |

## The authored form: `(defvisita …)`

| key | what it is |
|---|---|
| `:natural-state` | selections (context, namespace, kinds, name globs, selector, kept status paths) captured before the first write and diffed after the last undo |
| `:fixtures` | changes, each with an `:action` and a `:cleanup` |
| `:assertions` | operator-side observations |
| `:steps` | `(:place f)` `(:observe a)` `(:wait d)` `(:undo f)` `(:phase name)` `(:schedule …)` (expanded at load), in order |
| `:restore` | fixtures placed after every undo, before the diff (a sync back to the natural revision) |
| fixture `:undo-phase after-restore` | undo this fixture only after the `:restore` fixtures ran and the restore check settled — for what the restore still needs (a proxy the pinned clients point at until the sync points them back). That check leaves the fixture's created objects out (`restore-diff-held.json`); the final diff, after its undo, must find them gone. Last on a guard trip too. Refused where the cleanup has nothing to defer (`stop`, `transient`, `retained`) |
| `:guard` | pods that must stay Ready, not restart, and stay `:liveness-margin` (default 2) short of their liveness probe's `failureThreshold` — consecutive failures counted from `Unhealthy` events since the guard began, threshold and period read from the pod's own probe; a trip undoes at once — every fixture on the pod that tripped it first, then every other resize, then the rest in reverse placement order |
| `:preconditions` | assertion ids that gate the receipt (an A/B's "side A reproduced") |
| `:branch-contains` | `(:repo owner/name :branch b :trunk t)` — every branch the trial pins or dispatches must contain its trunk (GitHub compare, `behind_by == 0`); read at start (refusing before anything is written) and again before each placement naming the branch |
| `:allow`, `:settle` | diff allow-list additions; how long the restore may take to converge |
| `:params` | `((:name n :default "v") …)`; `(:param n)` anywhere else in the form is replaced by the bound value before the spec compiles. Bound from the spec default, under `params:` in the visita config (and `--set params.n=v`), under `--param n=v` (repeatable). An override or a reference that names no declared param is refused by name. `validate` prints each bound value and its layer; the Lease carries them as `ensaio.pleme.io/params` |

## Actions and their only valid cleanups

| action | cleanup | inverse |
|---|---|---|
| `annotate` | `restore-from-snapshot` | the captured value, or removal |
| `patch` (JSON merge) | `restore-from-snapshot` | every touched key back to its captured value |
| `resize-pod` (in place, `pods/{name}/resize`) | `restore-from-snapshot` (required) | the pod's captured resources; refused if the cpu `resizePolicy` would restart the container; not placed until `status.containerStatuses` converges |
| `rollout-restart` | `transient` (required) | none; `restartedAt` is allow-listed and the restore sync covers it |
| `dispatch-workflow` | `stop` (required) | cancel the run if still in flight — every run is stopped before any other undo |
| `delete-runner-pod` (`:effect mutate`) | `transient` (required) | none; the pod's controller replaces it. Deletes only the pod that runs one job of a run this trial dispatched |
| `argo-sync` | `transient` | none (it is usually the restore) |
| `rabbitmq-close-connections` | `transient` | none; zero closed is refused |
| `carve-namespace` (`:effect create`) | `own-inverse` (required) | delete the namespace (and its quota and limit range) uid-matched, then wait (default `300s`) until it has terminated; refused before any write if the namespace exists |
| `fence` (`:effect create`) | `own-inverse` (required) | delete the NetworkPolicies it created, uid-matched |
| `carve-node` (`:effect mutate`) | `own-inverse` (required) | remove exactly the taint and label it added, from the node it chose (uid-matched); never cordons or drains |
| `argocd-pause` (`:effect mutate`) | `own-inverse` (required) | put back the snapshotted `spec.syncPolicy` exactly (keys added since are removed), or the snapshotted `skip-reconcile` annotation |
| `apply-manifest` (`kubectl create`, `:effect create`) | `own-inverse` (required) | delete exactly the objects it created, each only while it carries the uid recorded at creation, then wait (bounded by `:timeout`, default `120s`) until they are gone; refused before any write if ANY object in the manifest already exists |
| `exec` (a mutating `kubectl exec`) | `own-inverse` with `:undo-argv`, else `transient` (required — an exec with neither is refused at load) | `:undo-argv` run in every pod the argv was attempted in; a non-zero exit fails the placement, which aborts the trial and undoes it |
| `carve-nodepool`, `chaos-engine`, `pod-chaos`, `network-chaos`, `io-chaos`, `time-chaos`, `stress-chaos`, `partition`, `fill-disk`, `signal` (`stop`), `aws-fis` | `own-inverse` (required) | see [Test hardware, a chaos engine, and faults](#test-hardware-a-chaos-engine-and-faults) |
| `delete-pod`, `signal` (`cont`/`term`/`kill`), `ec2-force-stop` | `transient` (required) | none; each still checks that it took effect |

### `delete-runner-pod`

```lisp
(:name "lose-runner" :effect mutate
 :cleanup (:transient (:reason "an ephemeral runner pod; its controller replaces it"))
 :action (:delete-runner-pod (:namespace "ci-spot" :run-of "ci" :job "suite (spot)" :wait "10m")))
```

Loses a runner on purpose, the way a spot interruption does, to see what a
workflow does with a lost runner. `:run-of` names a `dispatch-workflow` fixture
placed earlier. The pod is found from that run, never from a selector: the
run's job `:job` must be `in_progress` on a `runner_name`, and that runner must
be a pod in `:namespace`. Anything else is refused with nothing written, and the
refusal names the job, its state and its runner. `:wait` polls (every 10s,
bounded) until the job is running, for a job that starts only after another
ends, such as a retry. The pod's name, uid, node and the run and job ids are a
`steps.jsonl` line. The cleanup is `transient`: a runner pod is ephemeral and
its controller replaces it, so there is nothing to put back.

### `apply-manifest`

```lisp
(:name "proxy" :effect create :cleanup own-inverse
 :action (:apply-manifest (:context "stage-ctx" :namespace "stage"
                           :file "manifests/proxy.yaml"      ; relative to the spec file
                           :await-available ("proxy")       ; Deployments that must be Available
                           :timeout "2m")))                 ; bounds that wait and the delete
```

`:file` or `:yaml "…"` (inline, multi-document), never both. Every object needs
`apiVersion`, `kind` and `metadata.name` (`generateName` could not be found again
to delete), and a `metadata.namespace`, if set, must be the fixture's. The
created identities (kind, name, uid) are a `created` line in `steps.jsonl`; the
manifest as created, Secret values hashed, is `manifest-place-<name>.json`.
Add `:undo-phase after-restore` to the fixture (beside `:cleanup`) to keep the
objects until the restore has converged.

### `exec`

```lisp
(:name "squeeze" :effect mutate :cleanup own-inverse
 :action (:exec (:context "stage-ctx" :namespace "rabbitmq"
                 :selector "app=rabbitmq" :all #t        ; or :pod "rabbitmq-0"
                 :container "rabbitmq"
                 :argv ("rabbitmqctl" "set_vm_memory_high_watermark" "0.2")
                 :undo-argv ("rabbitmqctl" "set_vm_memory_high_watermark" "0.4"))))
```

`:pod` or `:selector`, never both; a selector takes the first Ready,
not-terminating pod by name, or every one with `:all #t`, and selecting none
fails the placement. `:container` is required (kubectl's default-container
pick is not a declaration). Without `:undo-argv` the fixture must say
`:cleanup (:transient (:reason "…"))`. A guard trip on a pod the exec ran in
undoes it first.

### `:absorb`

```lisp
(:name "occupy" :effect mutate :cleanup restore-from-snapshot
 :action (:annotate (:context "cicd" :namespace "argocd" :resource "secret" :name "stage-cluster"
                     :key "my-chart" :value "my-branch" :absorb #t)))
```

An absorbing `annotate` or `patch` reads the live object just before placing
and writes only keys it does not hold, or holds at the same value. A key held at
another value (another team's pin, even one set after the snapshot) refuses the
placement before anything is written, naming the key as a JSON pointer and the
live value; the fixture is not counted as placed, so nothing of it is undone,
and the steps stop and the run undoes what came before. A live read that fails
also refuses (the check cannot see what is held); an object that does not exist
holds nothing. Without `:absorb` a fixture may change a held value, which is
what a fault trial does.

### `plan-delta`

Terraform cannot be told to leave a live label alone, so a leaf's plan carries
every pin someone set by hand. `plan-delta` compares the branch's plan with the
trunk's plan for the same leaf, both from `terraform show -json` against the
same live state. Each changed leaf is keyed by address and JSON pointer
(`/metadata/0/labels/app.kubernetes.io~1name`), and each resource's action list
is one more entry (`@actions`), so a replace never reads as an update. A change
in both plans, identically, is absorbed (pending on trunk, not the branch's); a
change only in the branch must match an `--expect` (`address#/pointer`, matched
whole segment by segment, `*` for any address; an `update` the branch alone
introduces is covered by its expected paths); a trunk change the branch drops is
`kept` when an `--expect` covers it (the branch keeps a live value trunk would revert,
which is absorbing) and `vanished` otherwise. Held = nothing unexpected and nothing vanished. Refused: input that
is not a plan (no `format_version` or `resource_changes`, i.e. a state dump), an
errored plan, and two plans whose `prior_state` resources differ (outputs are left out: they echo each branch's own config). Sensitive values print
as `(sensitive)`. Arrays of different lengths compare whole.

## Carving an isolated space in any cluster

### The target registry (`visita` config, shikumi)

One `TieredConfig` root, `VisitaConfig`, folded by shikumi (app name `visita`):
`prescribed_default` → the discovered file (`$VISITA_CONFIG`, else
`$XDG_CONFIG_HOME/visita/visita.yaml` or `~/.config/visita/visita.yaml`) →
each `--config FILE` in order → `VISITA_*` env (`__` nests) → the typed flags
(`--operator`, `--lease-ttl`, `--lease-namespace`, `--lease-enabled`) →
`--set path=value`. Maps merge per key (targets from two files add up), lists
replace whole, an unknown key is refused naming the layer that wrote it. Under
`targets.<name>` the refusal is scoped to the entry: an unknown or ill-typed key
there disables that one target with the reason (`--target <name>` and
`:target` name it; every command prints it), and the other targets load.
`ensaio` ships only the mechanism; the facts (which clusters, which tiers)
come from the private layer that renders the file.

```yaml
targets:
  stage-us:                      # the name a spec's :target and --target use
    context: stage-us-ctx        # kube context
    tier: staging                # production | staging | development
    namespace: visita            # optional: where the run's lease lives
    carve:
      allow: [carve-namespace, fence, apply-manifest, annotate, patch]
      requiresWindow: false
      windowTag: stage-us        # optional; default: the target name
  lab:
    context: lab-ctx
    tier: development
    aws:                         # the only source of cloud credentials for aws-fis / ec2-force-stop
      profile: lab
      region: region-1
    stopWindows:                 # optional; a hold or extend whose span meets one is refused, naming it
      - name: daily-stop
        cron: "cron(0 19 * * ? *)"   # cron(...) six fields, a five-field unix line, or seven fields
        duration: 15m
        enabled: true            # default
    carve:
      allow: [carve-namespace, fence, apply-manifest, carve-nodepool, chaos-engine,
              pod-chaos, network-chaos, io-chaos, time-chaos, stress-chaos,
              delete-pod, partition, fill-disk, signal, aws-fis, ec2-force-stop]
lease:
  enabled: true                  # prescribed default
  ttl: 1h                        # prescribed default
  renewal: renewing              # default; fixed keeps the lease at max(now + ttl, hold)
  namespace: visita              # optional; overrides every target's
reaper:
  enabled: true                  # default; a leased run starts `reap --watch --run <id>` beside it
  every: 1m                      # default; the watch interval
  acquireGrace: 15m              # default; a watcher whose run never took its lease exits after this
  inCluster:
    enabled: true                # default; off places no in-cluster reaper
    tiers: [staging]             # default; the tiers whose runs carry one
    image: ""                    # required when on: <repo>@sha256:<digest> running `ensaio visita reap-cluster`
    schedule: "*/2 * * * *"      # default
    grace: 5m                    # default; how long past the deadline or expiry it waits
    owners:                      # default; namespaces labelled <group>/environment=<name> or env-<name>
      - {kind: Environment, valuePrefixes: ["", "env-"]}
credential:
  enabled: true                  # default; off skips the preflight
  margin: 15m                    # default
  blind: refuse                  # default; warn runs when the expiry cannot be read
interrupt:
  enabled: true                  # default; SIGINT/SIGTERM undo the run, then exit 128+signal
windows:
  dir: ~/.local/state/guardrail/windows.d   # default $XDG_STATE_HOME/guardrail/windows.d
extend:
  maxTotal: 12h                  # default; latest hold end, measured from the lease's acquireTime
  poll: 30s                      # default; how often a running :wait re-reads hold.json and the Lease deadline
  follow:
    enabled: true                # default; a running :wait holds to the Lease's granted deadline
  ackWait: 75s                   # default; how long extend waits for the running wait's ack
kubectl:
  clientValidation: true         # false adds --validate=false to creates (an apiserver without OpenAPI, e.g. engenho)
operator: alice                  # default $USER
```

A spec names `:target "stage-us"` and may then leave every `:context` out; the
target's context fills them, and the operator must pass `--target stage-us`
(a context the operator did not name is still never acted on). A raw-context
spec keeps working with `--allow-context`; if the raw context is a registry
target's, it inherits that target's guard and lease.

### Tier guard (load-rejected)

Every fixture (and its declared inverse) whose context is a registry target's is
checked when the spec loads, before anything is read:

- its class (the action's kebab name: `annotate`, `patch`, `resize-pod`,
  `rollout-restart`, `dispatch-workflow`, `argo-sync`,
  `rabbitmq-close-connections`, `apply-manifest`, `exec`, `carve-namespace`,
  `fence`, `carve-node`, `argocd-pause`, `delete-runner-pod`, `carve-nodepool`,
  `chaos-engine`, `pod-chaos`, `network-chaos`, `io-chaos`, `time-chaos`,
  `stress-chaos`, `delete-pod`, `partition`, `fill-disk`, `signal`, `aws-fis`,
  `ec2-force-stop`) must be in `carve.allow`;
- on a `requiresWindow` target, a guardrail change window tagged `windowTag`
  must be open now. Windows are read from guardrail's own files
  (`windows.d/*.json`, `{"changeWindows":[{"name","tag","start","end"}]}`, UTC
  `Z` times) through the `guardrail` crate, so the format has one owner.

A refusal names the fixture, target, tier and class. A `production` target that
does not require a window is refused as a config error.

### Lease (shared, visible, TTL)

For a run with a registry target and `lease.enabled`, after the natural state
is captured and before the first write, visita lists the
`coordination.k8s.io/v1` Leases labelled `ensaio.pleme.io/lease=visita` in the
lease namespace and refuses if an unexpired one (other than its own) covers any
of the same scope (`ns/<namespace>` for every selection and fixture,
`node/<selector>` for a carve-node). It then CREATES (never applies)
`visita-<run>`: `holderIdentity: <operator>/<run>`, `leaseDurationSeconds`,
annotations `ensaio.pleme.io/expires`, `/scope`, `/spec`, `/fixtures`,
`/renewal`. It is renewed while the run waits and polls (every ttl/3). A
`renewing` lease (the default) moves only to `now + ttl` and never to the hold,
so a dead or stuck holder lapses within one ttl and the reaper takes the run; a
renewal that finds the lease gone stops the run, which undoes. It is deleted, uid- and
holder-matched, after the last undo and the restore diff. The lease is held
through that diff, so `run` and `reap` leave the run's own `visita-<run>` out of
it; any other Lease a natural state selects is still diffed. `kubectl get leases -A -l
ensaio.pleme.io/lease=visita` shows who holds what, until when.

The run's plan (spec, placed fixtures, and the ledger of what each one created,
carved or snapshotted) is written to `$XDG_STATE_HOME/ensaio/visita/<run>/plan.json`
after every step, beside `natural-state.json`; that directory is also the
evidence directory unless `--evidence` is given.

### Reaper

`ensaio visita reap --target <name>` (or `--context <ctx>`) lists the visita
leases in the lease namespace, picks the expired ones held by this operator (or
exactly `--run <id>`, expired or not), and for each: replays the persisted undo
plan (in-order undos in reverse, then after-restore ones), places the spec's
`:restore` fixtures, re-captures and diffs against the run's natural state
(retried until `:settle`, as `run` does), releases the lease, and writes `reap-<ts>/restore-diff.json` and `reap.json`
(the `natural-state-restored` verdict). A lease held by another operator is
never touched (`--run` on one is refused). A run with no plan or natural state
on this machine is reported and its lease left in place. Exit 0 = every reaped
run restored.

`reap --watch` keeps sweeping every `reaper.every`. With `--run <id>` it waits
for that run: a lapsed lease is reaped, a released one ends the watch (exit 0).
`run` starts this watcher for its own lease by default (`reaper.enabled`), in
its own process group, logging to `<run>/reaper.log`; it needs nothing from the
run process, so a killed run is still put back.

### In-cluster reaper

The laptop reaper dies with the laptop's credentials. On a target whose tier is
in `reaper.inCluster.tiers`, `run` places the fixture `in-cluster-reaper` first,
right after the lease: a namespace `ensaio-reaper-<run>` holding a
ServiceAccount, a ConfigMap with the plan subset, and a CronJob, plus a
ClusterRole and ClusterRoleBinding owned by that namespace. Every two minutes
`ensaio visita reap-cluster` reads the run's Lease with no laptop and no cloud
credential. Past `ensaio.pleme.io/deadline` plus the grace, or past
`ensaio.pleme.io/expires` plus the grace with no renewal for a ttl, or with the
Lease gone, it deletes the plan's NodePools, its carved namespaces and the
namespaces an Environment of its manifests labels, then the Lease, then its own
namespace; the rest goes by garbage collection. A failed delete keeps the Lease
and the reaper for the next tick. The ClusterRole names every lease, pool and
namespace by `resourceNames`; only the owner-labelled namespaces need an
unnamed `list` and `delete`. Its own inverse removes it last, before the lease
is released. A run on such a target with no digest-pinned image is refused
before any write.

### Credential preflight

`run` and `extend` read the expiry of the AWS profile the target context's
kubeconfig exec uses (`--profile`, `AWS_PROFILE`, else `credential.profile` or
the process `AWS_PROFILE`): the SSO token cache entry for its `sso_session` or
start URL (following `source_profile`), else `aws configure
export-credentials` `Expiration`. A run whose planned end, or an extend whose
new end, is later than the expiry minus `credential.margin` is refused before
any write, naming the profile and the expiry. An unreadable expiry refuses
(`credential.blind warn` runs anyway). A context with no exec, or a non-AWS
exec, has nothing to expire.

### Signals

`run` installs SIGINT and SIGTERM handlers (`interrupt.enabled`), replacing an
inherited ignore (a run started from a background shell inherits SIGINT
ignored). A signal stops the steps at the next step or wait poll, undoes every
placed fixture from the plan, diffs, releases the lease and exits
`128 + signal`. SIGKILL cannot be caught: the reaper finishes that run.

### Extend

`ensaio visita extend --run <id> --by 2h` (or `--until <rfc3339>`; without
`--run`, the one visita lease this operator holds under `--target`/`--context`)
moves a held carve's end later. It works on a running run and on a held run
whose process is gone.

```mermaid
flowchart LR
  A[extend] --> R{refusals, before any write}
  R -->|past extend.maxTotal, not later, not our lease, finished| X[exit 1, typed reason]
  R -->|a NodeClaim expires first, no --allow-node-expiry| X
  R -->|a pool budget not nodes 0| X
  R -->|clear| L[patch lease expiry + deadline]
  L --> P[patch NodePool expireAfter]
  P --> H[hold.json]
  H --> W[running :wait re-reads every extend.poll]
```

| clock | moved by | observed by |
|---|---|---|
| the hold | `<run>/hold.json` (a `:wait` also writes its own end there) | a running `:wait` holds to `max(own end, hold.json)`; its step reads `ok, extended to <t>` |
| the lease | merge patch of `ensaio.pleme.io/deadline`; `ensaio.pleme.io/expires` too for a `fixed` lease | `reap`'s expiry sweep; a `fixed` lease renews to `max(now + ttl, hold)`; a `renewing` one to `now + ttl`, and a lapsed one refuses the extend |
| new nodes | merge patch of each placed pool's `spec.template.spec.expireAfter` to the minutes left, rounded up | Karpenter, for NodeClaims created after the patch; a `Never` or long-enough pool is not patched |

Existing nodes keep their expiry: a Karpenter v1 NodeClaim's `spec` is
immutable (`self == oldSelf`) and it expires at `creationTimestamp +
spec.expireAfter`. An extension past any node's expiry is refused, naming each
node, pool and expiry, unless `--allow-node-expiry`. The pool patch changes the
pool hash and drifts existing claims; a pool with no `nodes: "0"` budget over
`Drifted` is refused for that reason. An end that meets a target's stop window
is refused, naming it.

`--by` counts from the current end: `hold.json`, else the lease expiry. The cap
counts from the lease's `acquireTime`. Writes go to `<run>/extend-<ts>/steps.jsonl`
(`extend:lease`, `extend:nodepool:<name>`, `mutates: true`) and `extend.json`.
The reaper needs nothing new: it deletes the lease and the pools by their
recorded uids, which a patch does not change. `--run` reaps at once; the sweep
waits for the new expiry. Exit 0 = extended and held, 1 = refused, 2 = granted
but no live holder acknowledged it.

**The running wait follows the Lease.** The grant lives on the Lease
(`deadline`), not only in the local `hold.json`, so an extend from another
machine reaches the run. Every `extend.poll` the running `:wait` reads the
Lease; a deadline later than its own end is re-checked by the holder under the
same bounds (`extend.maxTotal`, node expiry unless the grant carried
`extend-allow-node-expiry`, pool budgets, stop windows). The holder then
acknowledges on the Lease: `deadline-held` (the deadline it answered) and
`deadline-held-refused` (the reason, when it keeps its own end). `extend`
waits `extend.ackWait` for that ack and reports `held-by-running-wait`,
`refused-by-running-wait` or `no-live-holder`. A refused deadline never
extends the wait. Off: `extend.follow.enabled: false`.

**In-cluster request.** A running run also answers an
`ensaio.pleme.io/extend-request: <RFC3339>` annotation on its Lease (written by
an in-cluster controller), every `extend.poll`. The same bounds apply as for
`extend --until`: `extend.maxTotal`, node expiry (no override), pool budgets and
stop windows. The answer goes on the Lease: `extend-answered` (the request it
answers, so it is answered once), then `extend-granted` (the new deadline,
also in `deadline`) or `extend-refused` (the typed reason). A read or write
failure leaves the request unanswered for the next poll. The Lease records the
policy in force: `extend-requests: enabled|disabled` and `extend-max-total`.
Off: `extend.requests.enabled: false`.

### The carve fixtures

```lisp
(:name "space" :effect create :cleanup own-inverse
 :action (:carve-namespace (:name "trial-1"
          :quota ((:name "pods" :value "10") (:name "requests.cpu" :value "2"))
          :limit-default ((:name "cpu" :value "500m"))
          :limit-default-request ((:name "cpu" :value "100m"))
          :timeout "5m")))
(:name "fence" :effect create :cleanup own-inverse :after ("space")
 :action (:fence (:namespace "trial-1"
          :egress (dns api-server (:service (:namespace "db" :name "pg")) (:namespace "monitoring"))
          :ingress ((:namespace "trial-1")))))
(:name "node" :effect mutate :cleanup own-inverse
 :action (:carve-node (:selector "pool=trial" :taint-key "ensaio.pleme.io/carved"
          :taint-value "trial-1" :label-key "ensaio.pleme.io/carved" :label-value "trial-1")))
(:name "pause" :effect mutate :cleanup own-inverse
 :action (:argocd-pause (:namespace "argocd" :application "my-app")))
```

- **carve-namespace** creates the Namespace (labelled `ensaio.pleme.io/run=<run>`),
  a `ResourceQuota` and a `LimitRange` named `ensaio-carve`, through the
  apply-manifest machinery: refused if the namespace exists, identities and
  uids recorded, deleted uid-matched and awaited until terminated. Prove it with
  a selection `(:kinds ("namespaces") :selector "ensaio.pleme.io/run")`: a
  namespace left behind is an `extra`.
- **fence** creates `ensaio-fence-deny` (all pods, Ingress+Egress, no rules)
  plus `ensaio-fence-egress`/`-ingress` admitting exactly the peers: `dns`
  (kube-system `k8s-app=kube-dns`, 53 UDP/TCP), `api-server` (egress only: the
  `default/kubernetes` Endpoints addresses as /32 ipBlocks with their ports;
  refused before any write when the cluster publishes none, as engenho does),
  `(:service (:namespace … :name …))` (its pod selector and target ports;
  refused if it has no selector), `(:namespace "n")`.
- **carve-node** picks the first schedulable node by name the selector returns,
  refuses if it already carries the taint key or the label key, and adds one
  `NoSchedule` taint and one label (there is no effect field, so `NoExecute`
  cannot be written); the undo removes exactly those and keeps every other
  taint. No cordon, no drain.
- **argocd-pause** reads the Application. Not owned by an ApplicationSet: it
  snapshots `spec.syncPolicy` and removes `automated`; the undo writes the
  snapshot back exactly. Owned by an ApplicationSet: removing `automated` would
  not hold, because the ApplicationSet controller regenerates the
  Application's spec from its template on its next reconcile and the pause
  silently lapses; so it sets `argocd.argoproj.io/skip-reconcile: "true"`,
  which stops the application controller reconciling the app at all. The
  ApplicationSet controller also rewrites annotations, keeping only the ones it
  is told to preserve, so the fixture refuses before any write unless the set
  lists the annotation in `spec.preservedFields.annotations` (or ignores
  `/metadata/annotations` through `ignoreApplicationDifferences`). The undo puts
  back the annotation's snapshotted value (removing it when it had none).

### Qualifications on the local lab cluster (2026-10-14)

| spec | verdict | what it proved |
|---|---|---|
| `qual-carve-namespace` | Certified | namespace + quota + limit range created, deleted, no run-labelled namespace left; lease acquired and released |
| `qual-carve-fence` | Certified | deny + egress (dns, namespace) + ingress policies on a carved namespace, removed in reverse; `api-server` refused before any write (engenho publishes no `kubernetes` Endpoints) |
| `qual-carve-node` | Certified | node `lab` tainted and labelled, both removed, node diff empty |
| `qual-carve-argocd-pause` | Certified | `automated` removed and the exact `syncPolicy` restored (Application CRD + one app seeded by `specs/fixtures/qual-argocd*.yaml`, no controller) |
| `qual-carve-guard-refused` | refused at validate (negative control) | production target: `carve-node` not allowed; `carve-namespace` outside a window |
| `qual-carve-reap` | reap: held | run with `--lease-ttl 30s` killed (`kill -9`) mid-wait with the namespace carved; `reap` before expiry found nothing, `--run` as another operator was refused, after expiry it deleted the namespace and the lease and judged the diff held |

### Restore coverage (load-rejected)

The restore diff sees only what `:natural-state` selects. A kind a fixture
creates outside every selection can be left behind and still read as restored.
So at load (`validate` and `run`) each fixture's footprint is computed
(`visita::coverage::footprints`), and the spec is refused while one kind of it
has no selection that reaches it: the same context, a matching kind
(`pvc`, `persistentvolumeclaim` and `persistentvolumeclaims` all match;
a group, when given, must be the kind's), the fixture's namespace for a
namespaced kind, and `:names` / `:selector` that admit the object.

| fixture | creates / causes / changes |
|---|---|
| `carve-namespace` | namespaces; resourcequotas with `:quota`; limitranges with `:limit-default*` |
| `fence`, `partition` | networkpolicies.networking.k8s.io in the namespace (and the peer namespace) |
| `carve-nodepool` | nodepools.karpenter.sh; causes nodeclaims.karpenter.sh and nodes (labelled `:label-key`, `karpenter.sh/nodepool`); deployments.apps with `:warm-up` |
| `carve-node` | changes nodes |
| `apply-manifest` | every kind in the manifest; a claim without `storageClassName: ""` or `volumeName` causes persistentvolumes; a StatefulSet's `volumeClaimTemplates` cause persistentvolumeclaims (and persistentvolumes) |
| `chaos-engine` | namespaces, customresourcedefinitions, every kind in `:manifest` |
| chaos fixtures | their `*chaos.chaos-mesh.org` object in the scope namespace |
| `annotate`, `patch`, `resize-pod`, `argocd-pause` | change their object |

A kind is required by what the diff can observe, not by what a namespace
deletion should take with it. A namespaced kind in a carved namespace is still
required: a namespace stuck in `Terminating` keeps its objects, and only a
selection on that kind lists them. A caused object is required when no owner
reference collects it (volumes, a StatefulSet's claims, nodes and nodeclaims);
pods, replicasets and endpoints go with their owner and are not. A caused
object carries no name or label the spec can know (a provisioned volume has no
labels), so a selection over it with `:names` or `:selector` does not count.

| Refused | Fix |
|---|---|
| fixture `x` creates *kind* in *ctx/ns*, which no :natural-state selection captures | add `(:namespace "ns" :kinds ("kind"))` |
| fixture `x` causes (provisioned for PersistentVolumeClaim/*n*) persistentvolumes | select `persistentvolumes` with no `:selector`, or give the claim `storageClassName: ""` |
| ... the selection over it excludes it by :names or :selector | widen the selection, or match the labels the fixture writes (`ensaio.pleme.io/run`, the pool label) |
| `:coverage-waiver needs a reason` | give the reason |

Off: `coverage.enabled: false` in the config, or `:coverage-waiver "<why>"` on
one spec; `report.json` and `summary.md` carry the reason. Coverage makes a
leftover visible as an `extra`; it does not give the diff a denominator. A
natural state that is empty before the trial still judges `Vacuous`, so keep
an anchor that exists before it (the `default` namespace in the `qual-carve-*`
specs). Tests: `ensaio-lib/tests/visita_coverage_test.rs`.

## Simulating a live system: `:simulates` (load-rejected)

A repro's numbers transfer only at the subject's live versions and size. A spec
that declares `:simulates`, or whose name or claim matches
`simulation.namePatterns` (default `repro`, `simulat`), is refused at load
unless the manifests hold (`vendaval::fidelity::check`):

```lisp
:simulates (:subject "subject-x"
  :versions ((:component "store" :live "26.6.1" :simulated "26.6.1"
              :source "SELECT version() on the live store" :read-at "2026-12-10T11:00:00Z"))
  :capacity ((:component "store" :subject "3 x 16 vCPU" :simulation "3 x 16 vCPU" :placement dedicated))
  :fidelity ((:aspect "traffic" :status approximated :why "generated at the observed rate")))
```

| Refused | Fix |
|---|---|
| a version row without `:source` or `:read-at`, or read more than `simulation.maxAge` (24h) ago | read it from the live system again |
| `:live` differs from `:simulated`, or `:placement shared`, with no fidelity row for that component | run at the live version on dedicated nodes, or add an `approximated` / `not-matched` row with `:why` |
| an empty table, a fidelity row without `:why` | fill it |

`report.json` carries `simulation` (subject, `blake3:` manifest hash, fidelity
rows, manifest) and `summary.md` opens with the fidelity table. Off:
`simulation.enabled: false`, or `:not-a-simulation "<why>"` on one spec.

### Hazards: an image pair that cannot reach the carve

`hazards` in the config name image pairs whose real behaviour bypasses the
carved stack (`imagesAll`: groups of image substrings, all present in the
spec's `:apply-manifest` manifests). Such a spec is refused unless `:rungs`
names one of the hazard's `satisfiedBy` rungs; the refusal carries `why` and
`read`. A hazard turns off with `enabled: false`. Tests:
`ensaio-lib/tests/visita_simulation_test.rs`.

## Test hardware, a chaos engine, and faults

A trial can bring its own hardware and its own chaos engine, break things on
them in a seeded order, and judge zero data loss — and still prove the cluster
is back. Every class below is its own tier-guard class (a target lists it in
`carve.allow`), carries its own inverse, checks that the fault actually took
effect (a fault that did nothing fails its placement, which aborts the trial
and undoes it), writes its evidence into the run directory, and is refused at
load when its shape is wrong. `specs/lab-chaos-delivery.visita.lisp` composes
them.

| class | cleanup | inverse | took effect when |
|---|---|---|---|
| `carve-nodepool` (`:effect create`) | `own-inverse` | delete the warm-up Deployment and the NodePool by uid, then wait (`:timeout`, default `15m`) until no node labelled `karpenter.sh/nodepool=<name>` is left; a node that outlives it is an undo error naming it | a warm-up node is Ready (with `:warm-up`), else the NodePool reports `Ready` |
| `chaos-engine` (`:effect create`) | `own-inverse` | delete every created object by uid (CRDs and webhook configurations included) and wait until gone; then list both webhook configuration kinds — any chaos webhook left is a **hard failure** naming each one | every rendered Deployment is Available and every DaemonSet has all desired pods Ready |
| `pod-chaos`, `network-chaos`, `io-chaos`, `time-chaos`, `stress-chaos` (`:effect create`) | `own-inverse` | delete the chaos object by uid and wait until its finalizer has recovered the target | the object's status reports `AllInjected`, or every record `Injected` (default wait `2m`) |
| `delete-pod` (`:effect mutate`) | `transient` | none; the controller replaces the pod | every deleted pod reads NotFound or with another uid |
| `partition` (`:effect create`) | `own-inverse` | delete the NetworkPolicies by uid | the declared probe exits 0 before the cut (else refused) and non-zero after it |
| `fill-disk` (`:effect create`) | `own-inverse` | `rm -f` the one file it allocated (in a pod of the selector if the first is gone) | `df` reads at most `:leave-free` (plus 2%, at least 16Mi) after the allocation |
| `signal` (`:effect mutate`) | `own-inverse` for `stop`, `transient` otherwise | `CONT` to every pid still stopped, then `/proc/<pid>/stat` must leave `T` | `stop`: every pid in state `T`; `cont`: none in `T`; `term`/`kill`: the pids are gone |
| `aws-fis` (`:effect mutate`) | `own-inverse` | stop the experiment if still pending, initiating or running (awaited), then delete the template if this run created it | the experiment reaches `running` or `completed`; `failed`, `stopped` or `cancelled` fails the placement |
| `ec2-force-stop` (`:effect mutate`) | `transient` | none; the NodePool replaces the instance | the instance reads `stopping`, `stopped`, `shutting-down` or `terminated` |

### `carve-nodepool`

```lisp
(:name "hardware" :effect create :cleanup own-inverse
 :action (:carve-nodepool (:name "lab-isolated"
          :node-class (:group "karpenter.k8s.aws" :kind "EC2NodeClass" :name "lab-class")
          :taint-key "lab.example/isolated" :taint-value "true"
          :label-key "lab.example/pool" :label-value "lab-isolated"
          :arch ("arm64") :capacity-types ("on-demand")
          :instance-categories ("m") :instance-sizes ("xlarge")
          :requirements ((:key "topology.kubernetes.io/zone" :operator "In" :values ("zone-a")))
          :cpu-limit "16" :memory-limit "64Gi" :ttl "6h"
          :warm-up (:namespace "lab" :image "registry.k8s.io/pause:3.9")
          :timeout "15m")))
```

Creates a `karpenter.sh/v1` NodePool referencing the named node class (read
before anything is written; a missing class refuses the run), with one
`NoSchedule` taint and one template label, the declared requirements and
limits, `expireAfter` from `:ttl` (else `Never`), and disruption that cannot
consolidate during the trial (`WhenEmpty`, `consolidateAfter: Never`, a
`nodes: "0"` budget) unless `:consolidation when-empty` or
`when-empty-or-underutilized` is declared: then `consolidateAfter` is
`:consolidate-after` (default `1m`) and the budgets are `nodes: "0"` over
`Drifted` and `100%` over `Empty` and `Underutilized`, so idle load nodes go
and `extend` still cannot drift them. `:sizing (:parallelism N :cpu-request Q
:node-cpu C)` replaces `:cpu-limit` with `N x Q + C` (one node of headroom). `:warm-up` places a pause Deployment that tolerates the
taint and selects the label, so a node exists before later fixtures; it is
removed first on undo. The `:natural-state` must select `nodepools…` and
`nodes` by a selector naming the label key, or the spec is refused at load:
the restore diff then proves the hardware is gone.

### `chaos-engine`

```lisp
(:name "engine" :effect create :cleanup own-inverse :after ("hardware")
 :action (:chaos-engine (:namespace "lab-chaos"
          :chart "chaos-mesh" :repo "https://charts.chaos-mesh.org" :version "2.7.2"  ; or :manifest "rendered.yaml"
          :node-selector ((:key "lab.example/pool" :value "lab-isolated"))
          :tolerations ((:key "lab.example/isolated" :value "true"))
          :socket-path "/run/containerd/containerd.sock" :runtime "containerd"
          :dns-server #f :timeout "10m")))
```

Installs Chaos Mesh from a pinned chart (`helm template --include-crds`, a
values file with `controllerManager.enableFilterNamespace: true`, the runtime
and socket path, the node selector and tolerations, no dashboard) or from a
pre-rendered `:manifest` (relative to the spec). Every Deployment, DaemonSet,
StatefulSet and Job is pinned to the node selector and tolerations whatever the
source says; every object carries `ensaio.pleme.io/run`; the namespace is
created first and deleted last. Refused before anything is read into the
snapshot if any `*.chaos-mesh.org` CRD or chaos webhook configuration already
exists — a visita never adopts an install it did not make. With namespace
filtering on, only namespaces annotated `chaos-mesh.org/inject: enabled` can be
injected: give the carved namespace `:annotations ((:key
"chaos-mesh.org/inject" :value "enabled"))`. When the trial carves a nodepool,
the engine must select its label and tolerate its taint (load-rejected
otherwise). A chart needs an exact `:version`.

### Chaos fixtures

```lisp
(:name "kill-sink" :effect create :cleanup own-inverse :after ("engine")
 :action (:pod-chaos (:scope (:namespace "lab" :selector "app=sink" :mode one)   ; one|all|fixed|fixed-percent|random-max-percent (+ :value)
          :action pod-kill :duration "30s" :timeout "2m")))                     ; pod-kill|pod-failure|container-kill
(:network-chaos (:scope … :fault (:partition (:direction both :target-selector "app=store"))))  ; to|from|both
(:network-chaos (:scope … :fault (:loss (:loss "25" :correlation "0"))))
(:network-chaos (:scope … :fault (:delay (:latency "200ms" :jitter "50ms"))))
(:network-chaos (:scope … :fault (:bandwidth (:rate "1mbps" :limit 100 :buffer 10000))))
(:network-chaos (:scope … :fault (:dns (:action error :patterns ("store.lab.*")))))  ; a DNSChaos
(:io-chaos (:scope … :volume-path "/data" :path "/data/**" :fault (:fault (:errno 5)) :methods ("fsync") :percent 50))
(:io-chaos (:scope … :volume-path "/data" :fault (:latency (:delay "100ms"))))
(:time-chaos (:scope … :time-offset "-10m" :clock-ids ("CLOCK_REALTIME")))
(:stress-chaos (:scope … :cpu (:workers 2 :load 80) :memory (:workers 1 :size "256MB")))
```

Each renders one `chaos-mesh.org/v1alpha1` object named `ensaio-<fixture>`
in the scope's namespace, created through the apply-manifest machinery and
deleted by uid. Selectors are equality terms (`k=v,k2=v2`). The trial must
hold a `chaos-engine` fixture placed (or `:after`) before each one.

### `delete-pod`

```lisp
(:name "lose-producer" :effect mutate :cleanup (:transient (:reason "its Deployment replaces it"))
 :action (:delete-pod (:namespace "lab" :selector "app=producer" :pick one :seed 3   ; one|all|(:count n)
          :grace-period 0 :force #t :timeout "2m")))
```

Pods are sorted by name and shuffled by `:seed` (default 0), so the same seed
deletes the same pods. A `:count` larger than the selection is refused before
any write. The deleted names and uids, and the pods that replaced them, are
`steps.jsonl` lines.

### `partition`

```lisp
(:name "cut" :effect create :cleanup own-inverse
 :action (:partition (:namespace "lab" :selector "app=producer"
          :peer-namespace "lab" :peer-selector "app=store" :direction to :deny-dns #t
          :probe (:container "producer" :argv ("nc" "-z" "-w" "2" "store" "5432")) :timeout "60s")))
```

`to` cuts A→B (an Egress policy on A admitting every pod but B's, and an
Ingress policy on B admitting every pod but A's); `from` mirrors it; `both`
does both. Each admitted peer is a complement term (`NotIn` on the namespace
or on one label), so nothing but the peer is cut; `:deny-dns` also leaves
`kube-system/k8s-app=kube-dns` out of the egress. A NetworkPolicy can only add
allows, so pods another policy already isolates in that direction (a `fence`)
are refused before any write: the partition would widen that policy or be
admitted by it — use `network-chaos` `:partition` there. The probe runs (read
only) in a Ready pod of the cut side: it must succeed before the cut and fail
after it.

### `fill-disk`

```lisp
(:name "full" :effect create :cleanup own-inverse
 :action (:fill-disk (:namespace "lab" :selector "app=store" :container "store"
          :path "/data" :leave-free "64Mi" :file ".ensaio-fill")))
```

Reads `df -P -k <path>` (the Available column, by header), allocates
`available - leave-free` bytes with `fallocate` into one file under `:path`,
and reads `df` again. Refused before any write when the path already has no
more than `:leave-free`. The undo removes exactly that file.

### `signal`

```lisp
(:name "freeze" :effect mutate :cleanup own-inverse
 :action (:signal (:namespace "lab" :pod "store-0" :container "store" :process "postgres" :signal stop)))
```

Finds the pids with `pgrep -x <process>` and sends `kill -s <SIG>`. PID 1 is
refused (a signal to a container's init is ignored without a handler, or ends
the container) unless `:shares-process-namespace #t`, which is checked against
the pod's own `spec.shareProcessNamespace`.

### `aws-fis` and `ec2-force-stop`

```lisp
(:name "fis" :effect mutate :cleanup own-inverse
 :action (:aws-fis (:template-id "EXT0000000000")))          ; or a typed template:
(:aws-fis (:role-arn "arn:aws:iam::000000000000:role/lab-fis"
           :template (:description "stop one lab instance"
                      :actions ((:name "stop" :action-id "aws:ec2:stop-instances" :targets ((:key "Instances" :value "lab"))))
                      :targets ((:name "lab" :resource-type "aws:ec2:instance" :selection-mode "COUNT(1)"
                                 :resource-tags ((:key "lab.example/pool" :value "lab-isolated")))))))
(:name "stop" :effect mutate :cleanup (:transient (:reason "the NodePool replaces it"))
 :action (:ec2-force-stop (:nodepool "hardware" :timeout "5m")))
```

Both run the closed `aws` verb (`aws [--profile p] [--region r] --output json
fis|ec2 …`). Credentials come only from the target: `targets.<name>.aws.profile`
and `.region` in the visita config; a spec has no field for them, and a spec
whose aws fixture's context is not a target with `aws` is refused at load. A
typed template gets `stopConditions: none` and the run tag, and is deleted on
undo; a `:template-id` is read before anything is written. `ec2-force-stop`
names a `carve-nodepool` fixture (load-rejected otherwise), takes the first
Ready node of that pool by name, and force-stops the instance in its
`providerID`.

### `(:schedule …)`

```lisp
(:schedule (:seed 7 :duration "20m" :interval ("45s" "120s") :hold ("30s" "90s")
            :faults ("kill-sink" "slow-sink" "fsync-fails" "lose-producer") :max-concurrent 2))
```

Expanded when the spec is prepared (validate, snapshot, diff, run) into
ordinary `(:phase …)`, `(:place …)`, `(:wait "Nms")` and `(:undo …)` steps.
The timeline is pleme-io/vendaval's seeded generator (`ScheduleSpec::generate`,
behind the `FaultScheduler` trait as `schedule::VendavalScheduler`): each
fixture becomes one equally weighted vendaval `FaultSpec` of the matching class
(`schedule::fault_spec`; its `target` is the fixture name), a start every
`:interval` (between the two bounds), a held fault kept for `:hold` (default:
the interval) and a transient one placed and undone at once, never more than
`:max-concurrent` at once, everything lifted by `:duration`. A start of a
fixture that is still placed is dropped, so no fixture is placed twice. The
same seed gives the same steps, and the expanded steps are what `plan.json`
records, so validation, the tier guard and the reaper see ordinary steps.

## Observations (operator-side kinds)

`RolloutSurgeBound` (recorded from `:record-from`, judged per generation on the
expected image; a rollout never seen mid-transition is Skipped, not held) ·
`LogWindow` (per pod; `:min-count` for `present`; vanished pods skipped) ·
`MetricInRange` (pod proxy `/metrics`) · `HpaBehavior` · `ExecMetric` (a
declared read-only command's number, recorded from a fixture, judged by
`:stat all|max|min`) · `WorkflowJobs` (the named jobs of a dispatched run: conclusion, log and
annotation texts) · `ObjectFields` (one object of any group, version and
kind, namespaced with `:target-namespace` or cluster-scoped without it, polled
every `:interval` until its `:wait-until` predicates hold or `:timeout` passes,
then judged by its `:expect` predicates; see below) · `DeliveryLedger`
(a declared verifier's acked ledger against each sink's delivered set, with a
required positive control; see below). Computed, never authored: `NaturalStateRestored`,
`StepsCompleted` and `GuardHeld` (the last two are gating preconditions, so an
aborted or guard-stopped run is Inconclusive even with a clean restore). A trip
is `GuardHeld` **Falsified**, never Skipped: its finding names the pod, the
signal (not Ready for n s, restarted, or n/threshold liveness failures) and the
time, and `report.json` carries it typed as `guard_trip`.

### WorkflowJobs

```lisp
(:id "chain" :kind WorkflowJobs :target "pipeline" :run-of "ci" :timeout "150m" :interval "60s"
 :jobs ((:job "suite (spot)" :conclusion "failure" :log-contains "shutdown signal")
        (:job "suite (retry)" :conclusion "skipped")
        (:job "suite" :conclusion "failure")))
```

Judges the jobs of a run a `dispatch-workflow` fixture started (`:run-of`),
read through the GitHub API. It needs no kube context. Each `:jobs` entry names
one job (exact name) and at least one of `:conclusion`, `:log-contains` and
`:annotation-contains` (a text or a list of texts). The run is polled every
`:interval` until every named job is `completed`, bounded by `:timeout`
(default `60m`, interval `30s`). Then each entry is judged: the conclusion, and
the texts in the job's log or its check annotations.

| how the watch ended | verdict |
|---|---|
| every named job completed | Held, or Falsified naming each job whose conclusion or texts differ |
| timeout with a named job still running or absent | Falsified: `still in_progress after 150m` or `never appeared` |
| Unauthorized, Forbidden or NotFound at once, or a log that cannot be read | Skipped, `unobserved (blind)` |

A job that never ran is absent, not skipped: a job skipped by its `if:` has the
conclusion `skipped`, and is judged as one. The observation of every read is
`jobs-<id>.jsonl`; the final state is `jobs-<id>.json`.

### ObjectFields

```lisp
(:id "drill" :kind ObjectFields :target "drill" :context "stage-ctx"
 :api-version "drills.example.io/v1" :resource-kind "DrillSession" :name "drill-a"
 :wait-until ((:path "status.terminal" :equals true) (:path "status.runId" :equals "run-2"))
 :timeout "25m" :interval "10s"
 :expect ((:path "status.pass" :equals true)
          (:path "status.rtoSeconds" :max 60)
          (:path "status.verdict" :one-of ("confirmed"))
          (:path "status.reads[0].failures" :equals 0)))
```

A path is dotted, with `[n]` indices (a numeric dot segment also indexes an
array). Each predicate is exactly one test: `:equals` (string, number or
boolean, compared with its JSON type), `:one-of`, `:min`/`:max` (inclusive,
either or both), `:present true`, `:absent true`. A bare `true`/`false` is a
boolean, because the lisp reader hands a symbol over as a string; `"60"` stays
a string. Paths and predicates are refused when the spec compiles;
`:api-version`, `:resource-kind`, `:name`, `:expect` and `:context` are
required at validation. `:wait-until` takes one predicate or a list; without
it the first answer is judged. Defaults: `:timeout 5m`, `:interval 10s`.

| how the watch ended | verdict |
|---|---|
| wait-until held | Held, or Falsified naming each failing predicate as `path: observed X, wanted Y` |
| timeout before wait-until held | Falsified: `timed out after …` plus every unmet wait-until predicate with its last observed value (or the object never found) |
| Forbidden / Unauthorized (at once), or the last read unreachable at the timeout | Skipped, `unobserved (blind)`, with the last observed values when there were any |

Every read is appended to `object-<id>.jsonl`; the final selected fields and
how the watch ended are in `object-<id>.json`, and the per-field values are the
verdict's subjects in `report.json` and `summary.md`.

### DeliveryLedger

```lisp
(:id "delivered" :kind DeliveryLedger :target "sinks" :target-namespace "lab"
 :selector "app=producer" :container "producer"            ; or :pod
 :command ("verify-ledger" "--json") :planted-gap "1/0/42" :max-duplicates 10)
```

Runs the declared verifier (a read-only exec, like `ExecMetric`) and reads its
JSON: `{"acked": [keys], "sinks": {"<sink>": [keys]}}`, a key being
`"producer/incarnation/sequence"` or `{"producer", "incarnation", "sequence",
"streamSeq"?}`. Per sink, pleme-io/vendaval's `AckLedger::check` (behind the
`LedgerChecker` trait as `ledger::VendavalChecker`) computes missing,
duplicates, unexpected and per-stream gaps. Two positive controls:
`:planted-gap` (`producer/incarnation/sequence` or `…/first-last`, required
and parsed at load) names acked records never delivered on purpose, which
every sink must report missing; and vendaval's `positive_control` plants one
more gap in each sink's deliveries and requires the checker to report exactly
it.

| what the verifier showed | verdict |
|---|---|
| every sink reports the planted gap, nothing else missing, duplicates within `:max-duplicates` (default 0) | Held |
| an acked id other than the planted one missing from a sink, or too many duplicates | Falsified, naming the sink and the ids |
| a sink that does not report the planted gap, a checker that fails its positive control, a verifier that exits non-zero or prints no `acked`/`sinks` | Skipped, `unobserved (blind)` |

The per-sink report and the verdict are `ledger-<id>.json`.

## Seals and their tiers

| guarantee | tier |
|---|---|
| nothing created in the target except an `:apply-manifest` fixture's objects | only-mitigated: `Create`/`Delete` verbs exist and the environment confines them (a create only after every object reads NotFound; a delete only of a recorded identity whose uid still matches) |
| an `:apply-manifest` deleting an object it did not create | run-caught: refused before the create, and uid-checked before every delete |
| what an exec / merge patch can do once allowed | only-mitigated |
| Secret values never reach the evidence (redacted at the recording boundary) | truly-unrepresentable for JSON reads |
| a branch behind its trunk deployed (silently reverting the trunk) | run-caught, before the write |
| unallowed contexts, Job-creating kinds, missing kind parameters, uncovered or non-invertible restores, wrong cleanup for an action, `:record-from` after its observe, undo of an unplaced fixture | parse/load-rejected |
| restored = empty diff over a non-empty set | run-caught |
| a fault that did nothing, a resize that never converged, a run that will not stop, a guard trip | run-caught |
| over-broad allow-list | only-mitigated (every absorbed change is counted) |
| an `:absorb` fixture overwriting a key the environment holds | run-caught, before the write |
| a branch plan changing more than its declared occupancy | run-caught by `plan-delta` (exit 1) |
| a fixture class a target does not allow, a write on a window-bound target outside a window, a production target without a window | load-rejected |
| two runs over the same selection at once | run-caught before the first write (the lease list); only-mitigated, since list-then-create is not atomic and two creates in the same instant can both pass |
| a carve fixture without its own inverse; a NoExecute taint | load-rejected; unrepresentable (carve-node has no effect field) |
| a dead run left behind | run-caught by `reap` once its lease expires; only-mitigated until the operator runs it |
| a hold extended past the cap, or past a node's fixed expiry | run-caught by `extend` before any write (typed refusal; `--allow-node-expiry` accepts the node loss by name) |
| a fault that did not take effect (a pod not replaced, a cut the probe still crosses, a fill `df` does not see, a signal `/proc` does not show, an experiment that never runs, an instance still running, a chaos never injected) | run-caught at placement, which aborts and undoes |
| adopting a chaos engine someone else installed | run-caught before the snapshot (`*.chaos-mesh.org` CRDs or chaos webhooks present) |
| a chaos webhook left after the engine's undo | run-caught; a hard undo failure naming each configuration |
| hardware that outlives its NodePool | run-caught by the bounded node wait and by the restore diff over the labelled nodes |
| cloud credentials in a spec | unrepresentable (no field); an aws fixture without target `aws` access is load-rejected |
| a delivery verdict from a verifier that cannot see a gap | load-rejected without `:planted-gap`; Skipped when the planted gap is not reported |
| an unpinned engine chart, an unpinned engine, a nodepool without limits or without a natural state over its hardware | load-rejected |

## Shared primitives and merges (recorded 2026-09-30)

- **In-place resize → `breathe-resize`.** The resize's decisions (`resizePolicy`
  restart check, QoS-preserving limit block, request block, subresource body,
  convergence) live in one pure crate in the breathe workspace, lifted out of
  `breathe-kube`. breathe's actuators (kube-rs) and visita's `resize-pod`
  (kubectl) both depend on it; neither holds a copy.
- **Owed in pleme-io/actions: `cargo-publish-each-member` cannot publish a new
  member that depends on an unchanged sibling.** `cargo set-version --bump`,
  run in one member's directory, bumps the WHOLE workspace (cargo-edit 0.13,
  reproduced), while the publisher skips unchanged members — so the new
  member's dependency requirement names a version never published, and every
  pass defers it ("dep not on registry yet"). Seen on breathe's release of
  `breathe-resize` (2026-09-30). Until the bump is `--package`-scoped, ensaio
  pins `breathe-resize` to breathe's commit by git.
- **burst-forge: not merged, not sunset — yet.** Compared 2026-09-30.
  burst-forge is an owned-cluster scale-test harness: it creates pods and Jobs,
  labels every node, scales AWS node groups and pauses the cluster-autoscaler,
  and restores to hardcoded values. visita subsumes its *lifecycle*
  (snapshot, derived inverses, restore verdict) and must never gain its writes.
  What would move here is its measurement core (`count_pod_states`, the
  milestone fold in `burst.rs`) as a generic population-timing observe. Sunset
  is owed and blocked on its consumers: the `experiment` skill (runs it), the
  Vector `burst_forge_http` source + `burst_forge_enrich`, shinryu and
  shinryu-mcp's schema and UDFs, the pangea/lava dashboards, and one private
  runbook. No flake input and no workflow depends on it. See burst-forge's
  README.
- **vendaval owns the fault schedule and the delivery ledger.** ensaio takes
  pleme-io/vendaval by git rev (like `breathe-resize`): the `(:schedule …)`
  timeline is its `ScheduleSpec::generate`, the ledger is its `AckLedger`
  checker and `positive_control`. The `FaultScheduler` and `LedgerChecker`
  traits stay as the seam; ensaio holds no second copy.
- **Owed inside ensaio: one budgeted poll.** viveiro's `cycle.rs` (come-up,
  drain, teardown budgets over an injectable `Clock`) and visita (await run,
  stop run, resize convergence, rollout watch, exec record, restore settle — six
  loops over `Instant` and real sleeps) implement the same "poll until the
  condition or the budget" shape independently. The merge is one primitive over
  viveiro's `Clock`, which would also make visita's tests stop sleeping. Not
  done tonight: it touches viveiro's tested FSM.

## Specs

`specs/qual-carve-*.visita.lisp` qualify the carve fixtures, the lease and the reaper on the local lab cluster through `specs/fixtures/qual-visita.yaml` (table above); `qual-carve-guard-refused` is the tier guard's negative control and must refuse at validate.

`specs/qual-runnerloss-*.visita.lisp` (neutral names) qualify a workflow that
retries a job whose runner was lost: the retry recovers, the escalation runs on a
scratch scale set, the switch off keeps the check red, and a real test failure is
never retried. The tests load each through the tier guard and rehearse it end to
end in the in-memory cluster; a target that does not allow `delete-runner-pod`
refuses the two that lose a runner. Their real-named twins are in the private nix
repo.

`specs/lab-chaos-delivery.visita.lisp` (neutral names: namespace `lab`,
nodepool `lab-isolated`) composes carve-namespace, fence, carve-nodepool,
chaos-engine, a workload, a seeded fault schedule and a DeliveryLedger; the
tests load it through the tier guard with every class allowed.

Public, neutral: `specs/qual-envtrial*.visita.lisp` (the local qualification,
its missing-inverse negative control, and the resize/guard negative controls,
seeded by `specs/fixtures/qual-envtrial.yaml`). Specs that name real tenants
live in the private nix repo (`ensaio-specs/`), never here.
