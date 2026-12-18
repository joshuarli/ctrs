# Smol Studio headless shootout: paired Linux timing pilot (2026-12-17 PT)

This follows the [initial Linux preflight](smol-studio-linux-initial-2026-12-17.md) after fixing the macOS-only temporary-directory mount in Studio. Both engines passed the exact container workload in **10 matched pairs**. This is a shared Linux runner product-path pilot, not a quiet-host score, a matched-resource comparison, or macOS evidence.

Median ctrs vs. Studio: fresh ready **61.2 ms vs. 9.924 s**; pinned
image load **186.2 ms vs. 3.575 s**; first container **37.4 ms vs.
317.8 ms**; warm start/exec/remove **63.1 ms vs. 304.3 ms**. The
separate fixture build was not comparable.

## Reproduce

Run the [pinned one-shot workflow](https://github.com/joshuarli/ctrs/blob/1493acd96b31b4a58467ea6cf1ea26406dae9cbc/.github/workflows/ctrs-smol-linux-timing-20261217.yml) on disposable x86-64 Linux with KVM. See the [exact job](https://github.com/joshuarli/ctrs/actions/runs/50215403580/job/154869802442) and [raw JSON-lines samples and logs](https://github.com/joshuarli/ctrs/actions/runs/50215403580/artifacts/17190804958). No timing includes package build or download. The Studio package was built
by the [pinned packaging job](https://github.com/joshuarli/ctrs/actions/runs/50213947926/job/154864963899)
and replayed by artifact ZIP, tarball and executable SHA-256. After artifact
expiry, rebuild the pinned fork with that job's donor packager/lock rather
than substituting upstream tip. The workflow uses
the documented ctrs native host setup in a private mount/network namespace,
and ordinary KVM access for Studio via the runner UID, existing KVM GID
and dropped capabilities (KVM API 12 confirmed). No GUI, default/shared Docker endpoint, or
changed device permissions. Each contender has its own empty state root,
HOME, Docker config and Unix socket. Only one engine runs at a time;
AB/BA order alternates, and the conditions are not pooled across runners. The host page cache is
not flushed, so later fresh-root samples are not machine-cold starts.

| Input | Observed identity |
|---|---|
| Host | Hosted Ubuntu x86-64; Linux 7.0.0-1018-aws x86_64 GNU/Linux; Intel(R) Xeon(R) 6975P-C; 4 assigned CPUs |
| ctrs | Published release `4a262b94b927e57da7f7b5b7a48a554fc6af72ed`; executable SHA-256 `21b4881febb6cabf3f1d421dd4246cca3dc511c89b69cdef27b1580c05178a01` |
| Studio | [fork at exact fix](https://github.com/laputa-systems/smol-studio/commit/9980c2f1e7f4c24fe2f9d39f5e6f14c8b820cdc1); source-built, not a shipped Linux package; executable SHA-256 `532171ec340ec1c61107669ff0e7460c87d0547e0a0a2cf44087e1aa04b00757` |
| Studio package | SHA-256 `ee7a1e43366abeea26c09e5207b984afd5c68626bf8c3678237ba26aca365aea`; packaged Smol/smolvm 1.41.3 from the donor's lock |
| Docker client | `Docker version 29.10.0, build fdd4b8e`, same packaged executable and explicit Unix endpoint on both arms |
| Linux amd64 image | `sha256:9701238475ce12ce9acc36ee0b81a162348599d701e35b99cc934a6c58439a58`; same offline archive bytes and output checked |

- ctrs live engine: `0.0.0` (API `1.54`), kernel `7.0.0-1018-aws`, storage driver `overlayfs`, reported CPU/memory 4 / 15702 MiB; buildx `github.com/docker/buildx v0.39.0 360040a78d6113dc84e5d4dcdf0f438e1be7a41f`.
- Studio live engine: `29.10.0` (API `1.57`), kernel `6.18.67`, storage driver `overlayfs`, reported CPU/memory 4 / 3941 MiB; buildx `github.com/docker/buildx v0.39.0 360040a78d6113dc84e5d4dcdf0f438e1be7a41f`.

Fresh ready means the first successful `docker info`, including Studio's
`--prepare-containers` guest initialization and Docker context publication.
Warm means the same locally loaded image already completed its first run. A
warm lifecycle starts a no-network container, executes `docker --version`,
and removes the exact container; output and cleanup are asserted. Each arm
has three warm repeats per pair and contributes their median. Build uses
the same Buildx plugin and preloaded base with no cache, then checks the
generated SHA-256 inside a runnable image. Restart reuses the initialized
root and verifies the offline image remains present. Retained runtime
services are included in the observed wall path; host resource attribution
was not collected. Cold ready is product first-use cost, not bare VM boot. The first ctrs
trial's slower cold-ready (3.159 s) and first-container (6.563 s) samples
are included; no cause has been established. Setup and config/layer checks
are outside each measured operation.

Every successful load was verified against the same 16 declared layer
diff IDs and the raw config SHA-256 extracted from an untimed Docker
export. Both engines independently reported amd64/Linux and returned
`Docker version 29.10.0, build fdd4b8e` from the same tag and an empty
container list after cleanup. The store IDs differ: ctrs tracks the config
ID above; Studio returned manifest/store ID
`sha256:25ff15f6cad81e6df573e0a4d66388880eab515583307e4fc4860c4633582c0f`.
Matching engine-local IDs is not a fixture requirement.

## Paired timings

| Cell | Pairs | ctrs median (ms) | Studio median (ms) | Paired ctrs/Studio ratio (95% bootstrap range) |
|---|---:|---:|---:|---:|
| Fresh root → usable Docker | 10 | 61.2 | 9924.0 | 0.009× (0.006–0.020) |
| Load pinned image | 10 | 186.2 | 3575.1 | 0.052× (0.050–0.053) |
| First verified container | 10 | 37.4 | 317.8 | 0.19× (0.11–0.54) |
| Warm container start | 10 | 22.1 | 141.4 | 0.16× (0.15–0.16) |
| Warm verified exec | 10 | 25.7 | 89.2 | 0.29× (0.28–0.31) |
| Warm container removal | 10 | 15.6 | 71.5 | 0.22× (0.21–0.24) |
| Warm start + exec + remove | 10 | 63.1 | 304.3 | 0.21× (0.21–0.22) |
| Uncached verified fixture build + load | 0 | — | — | Not comparable |
| Stopped initialized root → usable Docker | 8 | 61.5 | 2109.2 | 0.029× (0.028–0.030) |

The ratio is the geometric mean of within-pair ctrs/Studio elapsed time;
the range resamples complete pairs 10,000 times and describes this runner
only. It does not establish parity or a confidence bound across machines.
The defaults have materially different execution and durability boundaries:
ctrs runs directly on Linux; Studio runs a guest VM with its own resources,
Docker, BuildKit and persistent storage. No attribution or winner is claimed
beyond the measured paths, and unsupported cells are not credited.

### Per-pair inputs to the summary

Milliseconds. Each field is ctrs/Studio; warm fields are the three-repeat
medians. See the raw artifact for individual warm repeats and failures.

| Pair | First | Fresh root → usable Docker | Load pinned image | First verified container | Warm container start | Warm verified exec | Warm container removal | Warm start + exec + remove | Uncached verified fixture build + load | Stopped initialized root → usable Docker |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | ctrs | 3159.4/9995.4 | 198.5/3655.3 | 6562.7/337.2 | 21.9/141.5 | 25.8/94.8 | 15.9/84.9 | 63.2/309.5 | —/3150.2 | 59.6/2083.1 |
| 2 | Studio | 63.5/9798.4 | 190.1/3589.8 | 37.3/312.7 | 22.4/139.1 | 25.7/77.4 | 15.8/75.8 | 63.3/291.6 | —/2839.9 | 61.0/2127.7 |
| 3 | ctrs | 59.6/9949.7 | 191.4/3534.9 | 34.7/311.1 | 21.1/141.2 | 25.6/81.3 | 15.5/61.1 | 62.2/283.6 | —/— | 63.2/2138.5 |
| 4 | Studio | 61.5/9694.5 | 187.3/3562.2 | 36.4/321.5 | 22.3/127.9 | 25.2/86.8 | 15.6/71.4 | 62.3/279.1 | —/— | 60.0/2136.7 |
| 5 | ctrs | 59.3/9708.5 | 178.9/3557.6 | 37.3/311.4 | 22.0/144.9 | 24.8/90.6 | 14.9/66.8 | 62.0/315.5 | —/— | 64.3/2035.4 |
| 6 | Studio | 62.6/9951.0 | 177.3/3666.9 | 37.4/315.0 | 21.5/136.1 | 25.4/90.1 | 15.6/57.2 | 62.7/286.9 | —/— | 60.6/2077.1 |
| 7 | ctrs | 58.6/9948.5 | 190.1/3544.9 | 37.7/350.5 | 22.4/136.0 | 26.3/100.6 | 15.7/71.8 | 64.4/306.6 | —/— | 61.6/2081.7 |
| 8 | Studio | 64.6/9998.6 | 184.7/3622.2 | 38.4/334.3 | 23.2/145.8 | 27.1/82.6 | 16.9/93.0 | 66.9/319.3 | —/— | 61.4/2236.8 |
| 9 | ctrs | 60.9/9755.2 | 185.2/3548.9 | 37.7/320.6 | 22.9/160.8 | 27.0/90.0 | 17.3/61.8 | 66.3/306.6 | —/— | 62.9/2180.9 |
| 10 | Studio | 59.1/9899.5 | 173.1/3588.0 | 36.6/306.5 | 21.5/146.3 | 25.4/88.4 | 15.6/71.6 | 63.0/302.1 | —/— | 60.3/2076.8 |

## No paired build result

The hosted ctrs namespace has no external DNS by design. Its default
`docker-container` driver attempted to download the unseeded
`moby/buildkit:buildx-stable-1` bootstrap image and failed before running
the fixture in both trials. The Studio default built, loaded, ran and
verified the artifact in both trials (3.150 s and 2.840 s). The verified
payload SHA-256 was
`0441e55faa9e3573f537d17abbb0129e4d8cd75ef95ea0873c91aaa7762f6f30`.
The other eight pairs skipped the build on both arms. Those eight pairs
alone contribute to restart timing, because the first two have asymmetric
builder state. This is a missing offline build pairing, not a ctrs build
performance loss.

Earlier scratch attempts stopped on harness mistakes: treating the OCI
config digest as an engine-local image identifier, using a runner-owned
ctrs data directory, and reading a root-owned export. They were not
included as timings. Studio's prior mount error is tracked independently
in the initial preflight.

<details>
<summary>All per-arm samples (TSV, milliseconds)</summary>

~~~tsv
pair	arm	order	status	cold_ready	image_load	first_run	warm_run_0	warm_exec_0	warm_rm_0	warm_lifecycle_0	warm_run_1	warm_exec_1	warm_rm_1	warm_lifecycle_1	warm_run_2	warm_exec_2	warm_rm_2	warm_lifecycle_2	build	restart_ready
1	ctrs	1	ok	3159.419	198.512	6562.708	22.933	26.404	16.498	65.835	21.918	25.755	15.556	63.229	21.334	25.822	15.851	63.007		59.61
1	smol	2	ok	9995.432	3655.276	337.231	139.635	99.825	65.788	305.248	152.543	94.785	92.538	339.866	141.519	83.106	84.876	309.501	3150.179	2083.122
2	smol	1	ok	9798.367	3589.798	312.675	147.72	94.702	83.95	326.372	139.088	76.67	75.838	291.596	126.234	77.449	74.913	278.596	2839.878	2127.741
2	ctrs	2	ok	63.495	190.128	37.339	21.731	25.683	15.929	63.343	22.498	24.75	14.88	62.128	22.36	28.847	15.823	67.03		60.961
3	ctrs	1	ok	59.59	191.364	34.742	21.046	26.25	14.673	61.969	21.067	25.63	15.459	62.156	21.491	24.968	16.212	62.671		63.173
3	smol	2	ok	9949.742	3534.896	311.063	145.415	95.609	78.325	319.349	141.239	81.343	61.06	283.642	122.148	80.119	51.739	254.006		2138.497
4	smol	1	ok	9694.498	3562.234	321.532	149.925	115.373	77.914	343.212	122.601	86.777	56.902	266.28	127.895	79.798	71.357	279.05		2136.735
4	ctrs	2	ok	61.477	187.289	36.409	22.256	25.574	15.653	63.483	21.354	25.227	15.626	62.207	22.265	24.772	15.228	62.265		59.967
5	ctrs	1	ok	59.309	178.856	37.296	22.614	24.47	14.921	62.005	21.759	25.305	14.628	61.692	22.027	24.806	15.389	62.222		64.326
5	smol	2	ok	9708.452	3557.597	311.41	167.098	90.638	66.84	324.576	144.935	92.92	77.66	315.515	143.306	85.96	60.17	289.436		2035.361
6	smol	1	ok	9950.951	3666.905	315.039	139.147	90.086	57.218	286.451	136.102	93.888	56.884	286.874	127.74	81.542	78.13	287.412		2077.114
6	ctrs	2	ok	62.562	177.319	37.44	22.013	25.218	15.598	62.829	21.497	25.433	15.765	62.695	21.04	25.741	15	61.781		60.63
7	ctrs	1	ok	58.597	190.131	37.686	22.11	26.637	15.913	64.66	22.427	26.292	15.674	64.393	22.511	24.455	15.281	62.247		61.59
7	smol	2	ok	9948.454	3544.942	350.476	132.26	102.515	71.814	306.589	143.302	100.566	94.883	338.751	135.993	83.611	67.303	286.907		2081.739
8	smol	1	ok	9998.619	3622.212	334.337	134.192	89.886	95.251	319.329	158.253	82.601	93.009	333.863	145.8	81.609	64.584	291.993		2236.785
8	ctrs	2	ok	64.646	184.729	38.401	24.164	27.353	17.714	69.231	22.642	27.111	16.439	66.192	23.2	26.83	16.856	66.886		61.448
9	ctrs	1	ok	60.899	185.157	37.706	22.904	27.012	17.312	67.228	22.947	27.288	15.166	65.401	21.884	26.995	17.396	66.275		62.859
9	smol	2	ok	9755.16	3548.888	320.567	166.251	93.568	72.348	332.167	160.767	84.014	61.813	306.594	129.534	89.964	61.093	280.591		2180.903
10	smol	1	ok	9899.457	3587.995	306.53	146.267	99.173	56.621	302.061	162.387	88.423	75.026	325.836	124.849	77.9	71.579	274.328		2076.83
10	ctrs	2	ok	59.059	173.119	36.587	21.989	25.694	15.614	63.297	21.506	25.395	16.119	63.02	21.355	25.275	15.432	62.062		60.343
~~~

</details>

## Recommendation

Keep ctrs as the default for this Linux footprint. On this host its native
path had lower elapsed time for every matched lifecycle cell; it does not
establish build throughput, steady-state resource efficiency, or parity on
macOS. If a build comparison is needed, provide ctrs’s external BuildKit
with a separately pinned local bootstrap image before timing, without
opening the private namespace to the network. Do not extrapolate these
numbers beyond the pinned small workload.
