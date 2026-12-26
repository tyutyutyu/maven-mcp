//! Index workers and the memory claims of a build.

use super::*;

#[test]
fn cancellation_stops_every_worker_of_a_parallel_build_within_one_class() {
    const WORKERS: usize = 4;
    let root = TempDir::new().unwrap();
    let class = inspection_class("org/example/Demo");
    let names = (0..20)
        .map(|number| format!("org/example/Demo{number}.class"))
        .collect::<Vec<_>>();
    let entries = names
        .iter()
        .map(|name| (name.as_str(), class.as_slice()))
        .collect::<Vec<_>>();
    for jar in 0..2 * WORKERS {
        write_jar(
            &root
                .path()
                .join(format!("org/example/a{jar}/1.0/a{jar}-1.0.jar")),
            &entries,
        );
    }
    let token = CancellationToken::new();
    let visited = Arc::new(AtomicUsize::new(0));
    let (job, classes) = (token.clone(), Arc::clone(&visited));
    let (arrived, cancelled) = (Barrier::new(WORKERS), Barrier::new(WORKERS));
    let _observation = probe::observe(root.path(), move |_, event| {
        if event == probe::Event::ClassFile && classes.fetch_add(1, Ordering::SeqCst) < WORKERS {
            // Every worker is inside its first class when the request is cancelled.
            if arrived.wait().is_leader() {
                job.cancel();
            }
            cancelled.wait();
        }
    });

    let error = crate::blocking::scope(&token, || build_with_workers(root.path(), WORKERS, None))
        .unwrap_err();

    assert!(error.is::<Cancelled>(), "{error:#}");
    // No worker went on to a second class, and the build returned, so all of them ended.
    assert_eq!(visited.load(Ordering::SeqCst), WORKERS);
}

#[test]
fn cancellation_ends_a_jar_without_class_facts_during_its_metadata_phase() {
    let root = TempDir::new().unwrap();
    let jar = root
        .path()
        .join("org/example/demo/1.0/demo-1.0-sources.jar");
    write_jar(&jar, &[("org/example/Demo.java", b"class Demo {}")]);
    let identity = repository_identity(root.path(), &jar).unwrap();
    let token = CancellationToken::new();
    let job = token.clone();
    let _observation = probe::observe(root.path(), move |_, event| {
        if event == probe::Event::Opened {
            job.cancel();
        }
    });

    let error = load_jar_record(
        &jar,
        identity,
        1024,
        &mut ArchiveBudget::configured(),
        &token,
        &UnlimitedMemory,
    )
    .unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");

    // Both preflights observe it, so no ZIP reader sees the artifact of a cancelled job.
    let error = preflight_archive(&jar, &mut ArchiveBudget::configured(), &token).unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
    let error =
        preflight_directory(root.path(), &mut ArchiveBudget::configured(), &token).unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
}

#[test]
fn the_buffers_of_further_index_workers_grow_with_the_worker_count() {
    const ENTRY: usize = 1_000;
    let artifacts = [10_000_u64, 200_000_000, 46];
    let buffers = |workers| index_workers::extra_worker_bytes(artifacts, workers, ENTRY);

    assert_eq!(buffers(1), Vec::<u64>::new());
    // The largest artifact stands for the single worker of a serial build; each further
    // worker adds the buffers of the next largest one.
    assert_eq!(buffers(2), [10_000 + 217 * 512 + 1_000]);
    assert_eq!(buffers(3), [10_000 + 217 * 512 + 1_000, 46 + 512 + 1_000]);
    assert_eq!(buffers(64), buffers(3));
    // Neither the loaded directory nor the entry count of one JAR grows without bound.
    let huge = index_workers::extra_worker_bytes([u64::MAX; 2], 2, ENTRY);
    let entries = crate::config::max_jar_entries() as u64;
    assert_eq!(
        huge,
        [MAX_CENTRAL_DIRECTORY_BYTES + archive_scan::TAIL_BYTES + entries * 512 + 1_000]
    );
}

#[test]
fn index_workers_keep_item_order_and_report_the_first_failing_item() {
    let items = (0..64).collect::<Vec<usize>>();
    let token = CancellationToken::new();

    let doubled = index_workers::map_in_order(&items, 4, &token, |item| Ok(item * 2)).unwrap();
    assert_eq!(
        doubled,
        items.iter().map(|item| item * 2).collect::<Vec<_>>()
    );

    let error = index_workers::map_in_order(&items, 4, &token, |&item| {
        if item == 7 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            bail!("item 7");
        }
        if item == 40 {
            bail!("item 40");
        }
        Ok(item)
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "item 7");

    token.cancel();
    let error = index_workers::map_in_order(&items, 4, &token, |&item| Ok(item)).unwrap_err();
    assert!(error.is::<Cancelled>(), "{error:#}");
}

#[test]
fn the_index_workers_of_one_build_charge_the_same_limits() {
    let build = ArchiveLimits {
        entries: 3,
        ..ArchiveLimits::configured()
    }
    .budget();
    let (mut first, mut second) = (build.for_jar(), build.for_jar());
    let path = Path::new("/repository/demo-1.0.jar");
    first.reserve(path, &[b'x'; 10]).unwrap();
    second.reserve(path, &[b'x'; 10]).unwrap();
    first.reserve(path, &[b'x'; 10]).unwrap();
    assert_eq!(
        second.reserve(path, &[b'x'; 10]).unwrap_err().to_string(),
        "archive `demo-1.0.jar` exceeds `MAX_INDEX_ENTRIES` (4 > 3, counted over all archives)"
    );
    assert_eq!((first.charged.entries, second.charged.entries), (2, 1));

    const ENTRIES: usize = 100;
    const SIZE: usize = 64 * 1024;
    let total = (ENTRIES * SIZE) as u64;
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    write_shared_stream_jar(&jar, ENTRIES, SIZE);
    // Four archives inflate one byte more than the build may.
    let build = ArchiveLimits {
        inflated: 4 * total - 1,
        ..ArchiveLimits::configured()
    }
    .budget();
    let cancel = CancellationToken::new();
    let error = index_workers::map_in_order(&[(); 4], 4, &cancel, |()| {
        load_jar_record(
            &jar,
            demo_identity(),
            SIZE,
            &mut build.for_jar(),
            &cancel,
            &UnlimitedMemory,
        )
    })
    .unwrap_err();
    let error = error.to_string();
    assert!(
        error.starts_with("archive `demo-1.0.jar` exceeds `MAX_INDEX_INFLATED_BYTES` ("),
        "{error}"
    );
}

#[test]
fn a_build_whose_entry_names_exceed_the_budget_fails_before_collecting_them() {
    let root = TempDir::new().unwrap();
    let names = (0..200)
        .map(|number| format!("org/example/{}/{number}.txt", "n".repeat(1_000)))
        .collect::<Vec<_>>();
    let entries = names
        .iter()
        .map(|name| (name.as_str(), &b""[..]))
        .collect::<Vec<_>>();
    write_jar(
        &root.path().join("org/example/demo/1.0/demo-1.0.jar"),
        &entries,
    );
    let opened = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&opened);
    let _observation = probe::observe(root.path(), move |_, event| {
        if event == probe::Event::Opened {
            observed.fetch_add(1, Ordering::Relaxed);
        }
    });
    let build = |memory: &LimitedMemory| {
        let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
        let identity = repository_identity(root.path(), &jar).unwrap();
        MavenIndex::build_from_jars(
            root.path(),
            vec![(jar, identity)],
            20,
            1024,
            BuildResources {
                persisted: None,
                workers: 1,
                memory,
            },
        )
    };

    let small = LimitedMemory::new(500_000);
    let error = build(&small).unwrap_err();
    let exceeded = error.downcast_ref::<MemoryBudgetExceeded>().unwrap();
    assert!(exceeded.needed > exceeded.limit, "{error:#}");
    assert!(
        error.to_string().contains("MAX_PROJECT_INDEX_BYTES"),
        "{error:#}"
    );
    assert_eq!(opened.load(Ordering::Relaxed), 0, "no name was collected");
    assert_eq!(small.held(), 0);

    let large = LimitedMemory::new(u64::MAX);
    let index = build(&large).unwrap().0;
    assert_eq!(opened.load(Ordering::Relaxed), 1);
    // The upper bound was given back down to the measured size.
    assert!(
        large.held() < 2 * index.estimated_bytes(),
        "{}",
        large.held()
    );
    assert!(
        large.held() > index.estimated_bytes() / 2,
        "{}",
        large.held()
    );
}

#[test]
fn claims_grow_with_uncovered_class_facts_and_are_given_back_unless_settled() {
    const MIB: u64 = 1 << 20;
    let memory = LimitedMemory::new(4 * MIB);

    let mut claim = memory::Claim::new(&memory, 1_000).unwrap();
    claim.cover_facts(MIB).unwrap();
    assert_eq!(
        memory.held(),
        1_000,
        "a little is left to the measured size"
    );
    claim.cover_facts(2 * MIB).unwrap();
    assert_eq!(memory.held(), 1_000 + 2 * MIB);
    claim.cover_facts(8 * MIB).unwrap_err();
    drop(claim);
    assert_eq!(memory.held(), 0);

    memory::Claim::new(&memory, 1_000)
        .unwrap()
        .settle(3_000)
        .unwrap();
    assert_eq!(memory.held(), 3_000);
    memory::Claim::new(&memory, 1_000)
        .unwrap()
        .settle(8 * MIB)
        .unwrap_err();
    assert_eq!(memory.held(), 3_000);
}

#[test]
fn providers_are_claimed_at_their_size_while_they_are_collected() {
    let root = TempDir::new().unwrap();
    let jar = root.path().join("org/example/demo/1.0/demo-1.0.jar");
    // Every provider of a descriptor keeps its own copy of the service and entry names.
    let descriptor = format!("META-INF/services/{}", "s".repeat(4_000));
    let providers = (0..2_000)
        .map(|number| format!("p{number}\n"))
        .collect::<String>();
    write_jar(&jar, &[(&descriptor, providers.as_bytes())]);
    let identity = repository_identity(root.path(), &jar).unwrap();
    let memory = LimitedMemory::new(2_000_000);

    let error = MavenIndex::build_from_jars(
        root.path(),
        vec![(jar, identity)],
        20,
        64 * 1024,
        BuildResources {
            persisted: None,
            workers: 1,
            memory: &memory,
        },
    )
    .unwrap_err();

    let exceeded = error.downcast_ref::<MemoryBudgetExceeded>().unwrap();
    // The providers take about 16 MB; the build stops at the first claim beyond the limit.
    assert!(exceeded.needed < 4_000_000, "{exceeded}");
    assert_eq!(memory.held(), 0);
}

#[test]
fn the_fact_string_pool_charges_its_containers() {
    let mut pool = FactStringPool::default();
    for number in 0..100_000 {
        pool.intern(&format!("n{number}"));
    }

    let strings = pool
        .values
        .iter()
        .map(|value| memory::fact_string_bytes(value))
        .sum::<usize>();
    let value_list = pool.values.capacity() * size_of::<Arc<str>>();
    let lookup_slots = pool.ids.len() * (size_of::<(Arc<str>, FactStringId)>() + 1);

    assert!(pool.held_bytes() >= strings + value_list + lookup_slots);
}
