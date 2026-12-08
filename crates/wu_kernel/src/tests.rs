use super::*;
use gpui::{AppContext as _, Global, Task, TestAppContext, WeakEntity};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

trait TestGreeter: Send + Sync {
    fn greet(&self) -> &'static str;
}

struct FriendlyGreeter;

impl TestGreeter for FriendlyGreeter {
    fn greet(&self) -> &'static str {
        "hello from trait service"
    }
}

struct TestModel {
    label: &'static str,
}

#[derive(Debug)]
struct ServiceA;
#[derive(Debug)]
struct ServiceB;
#[derive(Debug)]
struct ServiceC;

const KEY_A: SharedServiceKey<ServiceA> = SharedServiceKey::new("test.service_a");
const KEY_B: SharedServiceKey<ServiceB> = SharedServiceKey::new("test.service_b");
const KEY_C: SharedServiceKey<ServiceC> = SharedServiceKey::new("test.service_c");
const KEY_GREETER: SharedServiceKey<dyn TestGreeter> = SharedServiceKey::new("test.greeter");
const KEY_MODEL: ForegroundServiceKey<TestModel> = ForegroundServiceKey::new("test.model");

struct ClosurePlugin {
    manifest: PluginManifest,
    on_activate: Box<dyn Fn(&mut PluginContext<'_>, &mut App) -> Result<()> + Send + Sync>,
}

impl ClosurePlugin {
    fn new(
        manifest: PluginManifest,
        on_activate: impl Fn(&mut PluginContext<'_>, &mut App) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            manifest,
            on_activate: Box::new(on_activate),
        }
    }
}

impl Plugin for ClosurePlugin {
    fn manifest(&self) -> PluginManifest {
        self.manifest.clone()
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        (self.on_activate)(plugin_context, cx)
    }
}

#[gpui::test]
fn test_deterministic_topological_order_and_optional_dependencies(cx: &mut TestAppContext) {
    let build_plugins = |order: &[&str]| {
        let log = Arc::new(Mutex::new(Vec::<PluginId>::new()));
        let registry = PluginRegistry::new();

        for &name in order {
            let log_clone = log.clone();
            match name {
                "a" => registry
                    .register(ClosurePlugin::new(
                        PluginManifest::new("plugin.a".into(), "A".into()).provides_shared(&KEY_A),
                        move |plugin_context, _| {
                            plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                            log_clone.lock().push("plugin.a".into());
                            Ok(())
                        },
                    ))
                    .unwrap(),
                "b" => registry
                    .register(ClosurePlugin::new(
                        PluginManifest::new("plugin.b".into(), "B".into())
                            .requires_shared(&KEY_A)
                            .provides_shared(&KEY_B),
                        move |plugin_context, _| {
                            let _a = plugin_context.shared(&KEY_A)?;
                            plugin_context.provide_shared(&KEY_B, Arc::new(ServiceB))?;
                            log_clone.lock().push("plugin.b".into());
                            Ok(())
                        },
                    ))
                    .unwrap(),
                "c" => registry
                    .register(ClosurePlugin::new(
                        PluginManifest::new("plugin.c".into(), "C".into())
                            .requires_shared(&KEY_B)
                            .optional_shared(&KEY_GREETER),
                        move |plugin_context, _| {
                            let _b = plugin_context.shared(&KEY_B)?;
                            assert!(plugin_context.try_shared(&KEY_GREETER)?.is_none());
                            log_clone.lock().push("plugin.c".into());
                            Ok(())
                        },
                    ))
                    .unwrap(),
                _ => unreachable!(),
            }
        }
        (registry, log)
    };

    let expected: Vec<PluginId> = vec!["plugin.a".into(), "plugin.b".into(), "plugin.c".into()];
    for permutation in [
        &["a", "b", "c"][..],
        &["c", "b", "a"][..],
        &["b", "c", "a"][..],
    ] {
        let (registry, log) = build_plugins(permutation);
        let activated = cx.update(|cx| registry.activate_all(cx)).unwrap();
        assert_eq!(activated, expected);
        assert_eq!(*log.lock(), expected);
    }
}

#[gpui::test]
fn test_missing_dependency_error(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.consumer".into(), "Consumer".into())
                .requires_shared(&KEY_A),
            |_, _| Ok(()),
        ))
        .unwrap();

    let error = cx.update(|cx| registry.activate_all(cx)).unwrap_err();
    assert_eq!(
        error,
        KernelError::MissingDependency {
            plugin_id: "plugin.consumer".into(),
            service_name: "test.service_a",
        }
    );
}

#[gpui::test]
fn test_cycle_detection_reports_exact_cycle(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.a".into(), "A".into())
                .provides_shared(&KEY_A)
                .requires_shared(&KEY_C),
            |_, _| Ok(()),
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.b".into(), "B".into())
                .provides_shared(&KEY_B)
                .requires_shared(&KEY_A),
            |_, _| Ok(()),
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.c".into(), "C".into())
                .provides_shared(&KEY_C)
                .requires_shared(&KEY_B),
            |_, _| Ok(()),
        ))
        .unwrap();

    let error = cx.update(|cx| registry.activate_all(cx)).unwrap_err();
    match error {
        KernelError::CycleDetected { cycle_path } => {
            assert_eq!(cycle_path.first(), cycle_path.last());
            assert_eq!(cycle_path.len(), 4);
            assert!(cycle_path.contains(&PluginId::from("plugin.a")));
            assert!(cycle_path.contains(&PluginId::from("plugin.b")));
            assert!(cycle_path.contains(&PluginId::from("plugin.c")));
        }
        other => panic!("expected CycleDetected, got {other:?}"),
    }
}

#[gpui::test]
fn test_undeclared_provision_and_dependency_rejected(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.bad_provide".into(), "Bad Provide".into()),
            |plugin_context, _| {
                let error = plugin_context
                    .provide_shared(&KEY_A, Arc::new(ServiceA))
                    .unwrap_err();
                assert_eq!(
                    error,
                    KernelError::UndeclaredProvision {
                        plugin_id: "plugin.bad_provide".into(),
                        service_name: "test.service_a",
                    }
                );
                Ok(())
            },
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.bad_read".into(), "Bad Read".into()),
            |plugin_context, _| {
                let error = plugin_context.shared(&KEY_A).unwrap_err();
                assert_eq!(
                    error,
                    KernelError::UndeclaredDependency {
                        plugin_id: "plugin.bad_read".into(),
                        service_name: "test.service_a",
                    }
                );
                Ok(())
            },
        ))
        .unwrap();

    cx.update(|cx| registry.activate_all(cx)).unwrap();
}

#[gpui::test]
fn test_effect_scope_lifo_subscription_and_task_cancellation(cx: &mut TestAppContext) {
    struct PingGlobal;
    impl Global for PingGlobal {}

    cx.update(|cx| cx.set_global(PingGlobal));
    let registry = cx.update(|cx| init(cx));
    let disposal_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let observer_hits = Arc::new(AtomicUsize::new(0));
    let timer_completed = Arc::new(AtomicBool::new(false));

    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.effects".into(), "Effects".into()),
            {
                let disposal_order = disposal_order.clone();
                let observer_hits = observer_hits.clone();
                let timer_completed = timer_completed.clone();
                move |plugin_context, cx| {
                    let first_order = disposal_order.clone();
                    plugin_context.effects().effect(move |_| {
                        first_order.lock().push("first");
                    });

                    let hits = observer_hits.clone();
                    let subscription = cx.observe_global::<PingGlobal>(move |_| {
                        hits.fetch_add(1, Ordering::SeqCst);
                    });
                    plugin_context.effects().retain_subscription(subscription);

                    let completed = timer_completed.clone();
                    let task = cx.spawn(async move |cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        completed.store(true, Ordering::SeqCst);
                    });
                    plugin_context.effects().retain_task(task);

                    let second_order = disposal_order.clone();
                    plugin_context.effects().effect(move |_| {
                        second_order.lock().push("second");
                    });
                    Ok(())
                }
            },
        ))
        .unwrap();

    cx.update(|cx| registry.activate_all(cx)).unwrap();
    cx.update(|cx| cx.set_global(PingGlobal));
    assert_eq!(observer_hits.load(Ordering::SeqCst), 1);

    cx.update(|cx| registry.deactivate_plugin(&"plugin.effects".into(), cx))
        .unwrap();
    assert_eq!(*disposal_order.lock(), vec!["second", "first"]);

    cx.update(|cx| cx.set_global(PingGlobal));
    assert_eq!(observer_hits.load(Ordering::SeqCst), 1);

    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    assert!(!timer_completed.load(Ordering::SeqCst));
}

#[gpui::test]
fn test_activation_failure_rolls_back_partial_effects_and_services(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let rolled_back = Arc::new(AtomicBool::new(false));

    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.failing".into(), "Failing".into()).provides_shared(&KEY_A),
            {
                let rolled_back = rolled_back.clone();
                move |plugin_context, _| {
                    plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                    let rolled_back = rolled_back.clone();
                    plugin_context.effects().effect(move |_| {
                        rolled_back.store(true, Ordering::SeqCst);
                    });
                    anyhow::bail!("simulated startup failure");
                }
            },
        ))
        .unwrap();

    let error = cx.update(|cx| registry.activate_all(cx)).unwrap_err();
    assert!(matches!(error, KernelError::ActivationFailed { .. }));
    assert!(rolled_back.load(Ordering::SeqCst));
    assert!(registry.try_shared(&KEY_A).is_none());
    assert!(!registry.is_active(&"plugin.failing".into()));
}

#[gpui::test]
fn failed_batch_undoes_new_dependencies_in_reverse_order(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let cleanup_order = Arc::new(Mutex::new(Vec::new()));
    let existing = PluginId::from("plugin.existing");
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new(existing.clone(), "Existing".into()).provides_shared(&KEY_A),
            |context, _| Ok(context.provide_shared(&KEY_A, Arc::new(ServiceA))?),
        ))
        .unwrap();
    cx.update(|cx| registry.activate_plugin(&existing, cx))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.dependency".into(), "Dependency".into())
                .requires_shared(&KEY_A)
                .provides_shared(&KEY_B),
            {
                let cleanup_order = cleanup_order.clone();
                move |context, _| {
                    context.provide_shared(&KEY_B, Arc::new(ServiceB))?;
                    let cleanup_order = cleanup_order.clone();
                    context
                        .effects()
                        .effect(move |_| cleanup_order.lock().push("dependency"));
                    Ok(())
                }
            },
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.middle".into(), "Middle".into())
                .requires_shared(&KEY_B)
                .provides_shared(&KEY_C),
            {
                let cleanup_order = cleanup_order.clone();
                move |context, _| {
                    context.provide_shared(&KEY_C, Arc::new(ServiceC))?;
                    let cleanup_order = cleanup_order.clone();
                    context
                        .effects()
                        .effect(move |_| cleanup_order.lock().push("middle"));
                    Ok(())
                }
            },
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.failing".into(), "Failing".into()).requires_shared(&KEY_C),
            |_, _| anyhow::bail!("activation failure"),
        ))
        .unwrap();

    let result = cx.update(|cx| registry.activate_plugin(&"plugin.failing".into(), cx));
    assert!(matches!(result, Err(KernelError::ActivationFailed { .. })));
    assert_eq!(*cleanup_order.lock(), ["middle", "dependency"]);
    assert_eq!(registry.active_plugins(), [existing]);
    assert!(registry.try_shared(&KEY_A).is_some());
    assert!(registry.try_shared(&KEY_B).is_none());
    assert!(registry.try_shared(&KEY_C).is_none());
}

#[gpui::test]
fn failed_batch_keeps_a_completed_one_shot_and_its_services(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let dependency = PluginId::from("plugin.dependency");
    let legacy = PluginId::from("plugin.legacy");
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new(dependency.clone(), "Dependency".into()).provides_shared(&KEY_A),
            |context, _| Ok(context.provide_shared(&KEY_A, Arc::new(ServiceA))?),
        ))
        .unwrap();
    registry
        .register(LegacyInitPlugin::new(
            PluginManifest::new(legacy.clone(), "Legacy".into())
                .requires_shared(&KEY_A)
                .provides_shared(&KEY_B),
            |context, _| Ok(context.provide_shared(&KEY_B, Arc::new(ServiceB))?),
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.scoped".into(), "Scoped".into())
                .requires_shared(&KEY_B)
                .provides_shared(&KEY_C),
            |context, _| Ok(context.provide_shared(&KEY_C, Arc::new(ServiceC))?),
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.failing".into(), "Failing".into()).requires_shared(&KEY_C),
            |_, _| anyhow::bail!("activation failure"),
        ))
        .unwrap();

    let result = cx.update(|cx| registry.activate_all(cx));
    assert!(matches!(result, Err(KernelError::ActivationFailed { .. })));
    assert_eq!(registry.active_plugins(), [dependency, legacy]);
    assert!(registry.try_shared(&KEY_A).is_some());
    assert!(registry.try_shared(&KEY_B).is_some());
    assert!(registry.try_shared(&KEY_C).is_none());
}

#[gpui::test]
fn test_cascading_reverse_topological_deactivation(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let teardown_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.a".into(), "A".into()).provides_shared(&KEY_A),
            {
                let teardown_order = teardown_order.clone();
                move |plugin_context, _| {
                    plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                    let teardown_order = teardown_order.clone();
                    plugin_context
                        .effects()
                        .effect(move |_| teardown_order.lock().push("a"));
                    Ok(())
                }
            },
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.b".into(), "B".into())
                .requires_shared(&KEY_A)
                .provides_shared(&KEY_B),
            {
                let teardown_order = teardown_order.clone();
                move |plugin_context, _| {
                    plugin_context.provide_shared(&KEY_B, Arc::new(ServiceB))?;
                    let teardown_order = teardown_order.clone();
                    plugin_context
                        .effects()
                        .effect(move |_| teardown_order.lock().push("b"));
                    Ok(())
                }
            },
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.c".into(), "C".into()).requires_shared(&KEY_B),
            {
                let teardown_order = teardown_order.clone();
                move |plugin_context, _| {
                    let teardown_order = teardown_order.clone();
                    plugin_context
                        .effects()
                        .effect(move |_| teardown_order.lock().push("c"));
                    Ok(())
                }
            },
        ))
        .unwrap();

    cx.update(|cx| registry.activate_all(cx)).unwrap();
    let deactivated = cx
        .update(|cx| registry.deactivate_plugin(&"plugin.a".into(), cx))
        .unwrap();
    assert_eq!(
        deactivated,
        vec![
            PluginId::from("plugin.c"),
            PluginId::from("plugin.b"),
            PluginId::from("plugin.a"),
        ]
    );
    assert_eq!(*teardown_order.lock(), vec!["c", "b", "a"]);
    assert!(registry.active_plugins().is_empty());
}

#[gpui::test]
async fn test_before_deactivate_guard_veto_and_approval(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let allow_unload = Arc::new(AtomicBool::new(false));

    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.guarded".into(), "Guarded".into()),
            {
                let allow_unload = allow_unload.clone();
                move |plugin_context, _| {
                    let allow_unload = allow_unload.clone();
                    plugin_context.effects().on_before_deactivate(move |cx| {
                        let allow = allow_unload.load(Ordering::SeqCst);
                        cx.spawn(async move |_| Ok(allow))
                    });
                    Ok(())
                }
            },
        ))
        .unwrap();

    cx.update(|cx| registry.activate_all(cx)).unwrap();

    let veto_task =
        cx.update(|cx| registry.request_deactivate_plugin(&"plugin.guarded".into(), cx));
    cx.run_until_parked();
    assert_eq!(
        veto_task.await.unwrap_err(),
        KernelError::DeactivationVetoed {
            plugin_id: "plugin.guarded".into(),
        }
    );
    assert!(registry.is_active(&"plugin.guarded".into()));

    allow_unload.store(true, Ordering::SeqCst);
    let approve_task =
        cx.update(|cx| registry.request_deactivate_plugin(&"plugin.guarded".into(), cx));
    cx.run_until_parked();
    assert_eq!(
        approve_task.await.unwrap(),
        vec![PluginId::from("plugin.guarded")]
    );
    assert!(!registry.is_active(&"plugin.guarded".into()));
}

#[gpui::test]
async fn a_pending_disable_cannot_override_a_new_enable(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let plugin_id = PluginId::from("plugin.guarded");
    let guard_started = Arc::new(AtomicBool::new(false));
    let guard_delay = Duration::from_millis(50);
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new(plugin_id.clone(), "Guarded".into()),
            {
                let guard_started = guard_started.clone();
                move |context, _| {
                    let guard_started = guard_started.clone();
                    context.effects().on_before_deactivate(move |cx| {
                        guard_started.store(true, Ordering::SeqCst);
                        cx.spawn(async move |cx| {
                            cx.background_executor().timer(guard_delay).await;
                            Ok(true)
                        })
                    });
                    Ok(())
                }
            },
        ))
        .unwrap();
    cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
        .unwrap();

    let disable = cx.update(|cx| registry.request_deactivate_plugin(&plugin_id, cx));
    cx.run_until_parked();
    assert!(guard_started.load(Ordering::SeqCst));
    assert!(
        cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
            .unwrap()
            .is_empty()
    );
    cx.executor().advance_clock(guard_delay);
    cx.run_until_parked();

    assert_eq!(
        disable.await.unwrap_err(),
        KernelError::DeactivationSuperseded {
            plugin_id: plugin_id.clone(),
        }
    );
    assert!(registry.is_active(&plugin_id));
}

#[gpui::test]
async fn a_changed_cascade_does_not_use_an_old_approval(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let plugin_id = PluginId::from("plugin.guarded");
    let dependent_id = PluginId::from("plugin.dependent");
    let guard_delay = Duration::from_millis(50);
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new(plugin_id.clone(), "Guarded".into()).provides_shared(&KEY_A),
            move |context, _| {
                context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                context.effects().on_before_deactivate(move |cx| {
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(guard_delay).await;
                        Ok(true)
                    })
                });
                Ok(())
            },
        ))
        .unwrap();
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new(dependent_id.clone(), "Dependent".into()).requires_shared(&KEY_A),
            |context, _| {
                context
                    .effects()
                    .on_before_deactivate(|_| Task::ready(Ok(false)));
                Ok(())
            },
        ))
        .unwrap();
    cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
        .unwrap();

    let disable = cx.update(|cx| registry.request_deactivate_plugin(&plugin_id, cx));
    cx.run_until_parked();
    cx.update(|cx| registry.activate_plugin(&dependent_id, cx))
        .unwrap();
    cx.executor().advance_clock(guard_delay);
    cx.run_until_parked();

    assert_eq!(
        disable.await.unwrap_err(),
        KernelError::DeactivationSuperseded {
            plugin_id: plugin_id.clone(),
        }
    );
    assert!(registry.is_active(&plugin_id));
    assert!(registry.is_active(&dependent_id));
}

#[gpui::test]
fn test_trait_object_foreground_service_and_reversibility(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    let weak_model: Arc<Mutex<Option<WeakEntity<TestModel>>>> = Arc::new(Mutex::new(None));

    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.reversible".into(), "Reversible".into())
                .provides_shared(&KEY_GREETER)
                .provides_foreground(&KEY_MODEL),
            {
                let weak_model = weak_model.clone();
                move |plugin_context, cx| {
                    plugin_context.provide_shared(&KEY_GREETER, Arc::new(FriendlyGreeter))?;
                    let entity = cx.new(|_| TestModel { label: "active" });
                    *weak_model.lock() = Some(entity.downgrade());
                    plugin_context.provide_foreground(&KEY_MODEL, entity)?;
                    Ok(())
                }
            },
        ))
        .unwrap();

    cx.update(|cx| {
        verify_plugin_reversibility(
            &registry,
            &"plugin.reversible".into(),
            |registry, cx| {
                let greeter = registry.shared(&KEY_GREETER)?;
                assert_eq!(greeter.greet(), "hello from trait service");
                let model = registry.foreground(&KEY_MODEL)?;
                assert_eq!(model.read(cx).label, "active");
                Ok(())
            },
            cx,
        )
        .unwrap();
    });

    cx.run_until_parked();
    let weak = weak_model.lock().take().unwrap();
    weak.assert_released();
}

#[gpui::test]
fn test_legacy_init_plugin_cannot_be_deactivated(cx: &mut TestAppContext) {
    let registry = PluginRegistry::new();
    registry
        .register(LegacyInitPlugin::new(
            PluginManifest::new("plugin.legacy".into(), "Legacy".into()).provides_shared(&KEY_A),
            |plugin_context, _| {
                plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                Ok(())
            },
        ))
        .unwrap();

    cx.update(|cx| registry.activate_all(cx)).unwrap();
    assert!(registry.shared(&KEY_A).is_ok());

    let error = cx
        .update(|cx| registry.deactivate_plugin(&"plugin.legacy".into(), cx))
        .unwrap_err();
    assert_eq!(
        error,
        KernelError::DeactivationBlocked {
            plugin_id: "plugin.legacy".into(),
            blocking_plugin: "plugin.legacy".into(),
        }
    );
    assert!(registry.is_active(&"plugin.legacy".into()));
    assert!(registry.shared(&KEY_A).is_ok());
}

#[gpui::test]
async fn test_deactivation_cascading_into_a_non_reloadable_plugin_changes_nothing(
    cx: &mut TestAppContext,
) {
    let registry = PluginRegistry::new();
    let provider_disposed = Arc::new(AtomicBool::new(false));
    registry
        .register(ClosurePlugin::new(
            PluginManifest::new("plugin.provider".into(), "Provider".into())
                .provides_shared(&KEY_A),
            {
                let provider_disposed = provider_disposed.clone();
                move |plugin_context, _| {
                    plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                    let provider_disposed = provider_disposed.clone();
                    plugin_context.effects().effect(move |_| {
                        provider_disposed.store(true, Ordering::SeqCst);
                    });
                    Ok(())
                }
            },
        ))
        .unwrap();
    registry
        .register(LegacyInitPlugin::new(
            PluginManifest::new("plugin.boot".into(), "Boot".into()).requires_shared(&KEY_A),
            |plugin_context, _| {
                plugin_context.shared(&KEY_A)?;
                Ok(())
            },
        ))
        .unwrap();
    cx.update(|cx| registry.activate_all(cx)).unwrap();

    let expected = KernelError::DeactivationBlocked {
        plugin_id: "plugin.provider".into(),
        blocking_plugin: "plugin.boot".into(),
    };
    let error = cx
        .update(|cx| registry.deactivate_plugin(&"plugin.provider".into(), cx))
        .unwrap_err();
    assert_eq!(error, expected);

    let request = cx.update(|cx| registry.request_deactivate_plugin(&"plugin.provider".into(), cx));
    cx.run_until_parked();
    assert_eq!(request.await.unwrap_err(), expected);

    assert!(registry.is_active(&"plugin.provider".into()));
    assert!(registry.is_active(&"plugin.boot".into()));
    assert!(registry.shared(&KEY_A).is_ok());
    assert!(!provider_disposed.load(Ordering::SeqCst));
}
