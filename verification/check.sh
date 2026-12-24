#!/usr/bin/env sh
set -eu

cd "$(dirname "$0")/.."
case "${1:-}" in
    ''|--mutations) ;;
    *) echo 'usage: sh verification/check.sh [--mutations]' >&2; exit 2 ;;
esac
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

jar=${AIOS_TLA_JAR:-"$scratch/tla2tools.jar"}
if [ -z "${AIOS_TLA_JAR:-}" ]; then
    curl --fail --silent --show-error --location \
        https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar \
        --output "$jar"
fi
printf '%s  %s\n' '936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88' "$jar" | sha256sum --check

for model in AsyncAdmission LinkSuspend InboxOrder ListenerMesh RuntimeRestore NodeLink GrantDrain AsyncCallback CallbackQueue Continuation FiniteDispatch CreditHandoff GateDrain Assembly Availability InstanceReuse Notifications MessageRetention ScopeLifetime \
    ExclusiveResources ComponentRegistry TaskActivation InstanceCapacity StartupWake ScopedBindings \
    ManagedAssembly EffectCleanup CatalogWake RetirementWake FailureRecovery CapacityResume LocalChannel \
    ComposedLifecycle TreeHandoff OwnedPlugins ScopedCalls EffectSlots CodeUpdate NativeUnload ImageBranches ImageImports SlotReplacement Scheduling ReplicaRouting JointAdmission TaskScope RequestChannel NativeAdmission CollectorHandoff ScopedFibers FiberControl SerialWaits CapacityWaits SenderBackpressure; do
    java -XX:+UseParallelGC -Xmx512m -jar "$jar" -workers 2 -metadir "$scratch/$model" \
        -config "verification/$model.cfg" "verification/$model.tla"
done
if [ "${1:-}" = '--mutations' ]; then
    python3 verification/model_mutations.py "$jar"
fi
