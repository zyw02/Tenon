#!/usr/bin/env sh
set -eu

cd "$(dirname "$0")/.."
case "${1:-}" in
    ''|--mutations) ;;
    *) echo 'usage: sh verification/check.sh [--mutations]' >&2; exit 2 ;;
esac
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

jar=${AIOS_TLA_JAR:-"$PWD/target/tla2tools.jar"}
if [ ! -f "$jar" ]; then
    echo "Set AIOS_TLA_JAR to tla2tools.jar 1.7.4. See verification/README.md" >&2
    exit 1
fi
printf '%s  %s\n' '936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88' "$jar" | sha256sum --check

for model in AffinityHandoff FencedRecovery RetireSeal PlannedDecommission InstanceWatch CallOutcome InspectRevalidation MemberLink DialBudget DialRetry LinkTiming OfferLifecycle SourceDeadline ProfileTrust StandardProfile ImageRouting RoutedDeadline DirectoryRecovery AuthorityContinuity DirectedInspect ConcurrentInspect InvocationAffinity NodeSource InstanceDiscovery AsyncAdmission LinkSuspend InboxOrder ListenerMesh RuntimeRestore NodeLink GrantDrain AsyncCallback CallbackQueue Continuation FiniteDispatch CreditHandoff GateDrain Assembly Availability InstanceReuse Notifications MessageRetention ScopeLifetime \
    ApprovedSession MixedPool MeshLinks NamedPeerAssembly ProfileEventSlots ReferenceGrants ReferenceReservations RelayReferenceGrants \
    DeadlineTransfer ExclusiveResources ComponentRegistry TaskActivation InstanceCapacity StartupWake ScopedBindings \
    ManagedAssembly EffectCleanup CatalogWake RetirementWake RetirementReceipts FailureRecovery CapacityResume LocalChannel \
    ComposedLifecycle TreeHandoff OwnedPlugins ScopedCalls EffectSlots CodeUpdate NativeUnload ImageBranches ImageImports SlotReplacement Scheduling ReplicaRouting JointAdmission TaskScope RequestChannel NativeAdmission CollectorHandoff ScopedFibers FiberControl SerialWaits CapacityWaits SenderBackpressure; do
    java -XX:+UseParallelGC -Xmx512m -jar "$jar" -workers 2 -metadir "$scratch/$model" \
        -config "verification/$model.cfg" "verification/$model.tla"
done
if [ "${1:-}" = '--mutations' ]; then
    python3 verification/model_mutations.py "$jar"
fi
