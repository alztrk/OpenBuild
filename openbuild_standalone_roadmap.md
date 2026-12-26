# OpenBuild — Bağımsız Yeni Nesil Rust Build Sistemi & Paket Yöneticisi: Araştırma, Özellik Envanteri ve Yol Haritası

**Dosya:** `OPENBUILD-STANDALONE-ROADMAP.md`
**Tarih:** 2026-12-23
**Kapsam:** Hiç Cargo kurulmamış temiz bir makinede (yalnız `rustc` + linker/SDK ile) tek başına çalışabilen, `Cargo.toml` / `Cargo.lock` ile tam uyumlu, Cargo'dan yapısal olarak daha hızlı genel amaçlı Rust build sistemi ve paket yöneticisi.

---

## 1. Ürün Vizyonu ve Tasarım İlkeleri

OpenBuild, Cargo'nun etrafına sarılan geçici bir kabuk (wrapper) değil; Python ekosisteminde `uv`'nin `pip`'in yerini almasına benzer biçimde **Cargo'nun doğrudan yerini alabilen bağımsız bir Rust build sistemi ve paket yöneticisidir**.

### 5 Temel Mimari İlke
1. **Sıfır Cargo Bağımlılığı:** Temiz bir Windows/Linux/macOS makinesinde yalnızca `rustc` ve sistem linker'ı ile `openbuild new`, `add`, `fetch`, `build`, `run`, `test` işlemlerinin tamamını tek başına yürütür.
2. **%100 Ekosistem Uyumluluğu:** Mevcut 150.000+ crates.io paketinin ve Rust projelerinin tek satır değiştirmeden derlenebilmesi için `Cargo.toml`, `Cargo.lock` (v3/v4), `CARGO_*` build-script ortam değişkenleri ve `cargo::` yönerge protokolüyle tam uyumludur.
3. **Küresel, Kilitsiz, İçerik-Adresli Önbellek (Global AC + CAS):** Her proje ve Git worktree için yüzlerce bağımlılığı baştan derleyen izole `target/` modeli yerine makine genelinde tek paylaşımlı BLAKE3 CAS + NTFS Hardlink / ReFS CoW / Linux reflink kullanır.
4. **Sıkı Doğruluk (Fail-Open):** Girdileri, `dep-info` kayıtları veya ortam bağımlılıkları kesin doğrulanamayan hiçbir birim için yanlış cache hit üretmez; güvenli biçimde derleyiciyi çalıştırır.
5. **Tek Statik İkili & Arka Plan Servissiz Çekirdek:** Kullanıcıya tek bir hızlı `openbuild` ikilisi sunulur; kilitlenen/RAM tüketen arka plan daemon'ı zorunlu değildir.

---

## 2. Detaylı Teknik Araştırma

### 2.1 Cargo Neden Yavaş? (Doğrulanmış Yapısal Darboğazlar)
Cargo ekibinin kendi 2026 vizyon belgelerinde (*A Vision for Cargo*, Ağustos 2026) ve OpenTaskbar yerel ölçümlerimizde doğrulanan 6 yapısal darboğaz:

| Darboğaz | Cargo'daki Mevcut Durum | OpenBuild Çözümü |
| :--- | :--- | :--- |
| **Global Paket Önbellek Kilidi** | İki süreç/ajan aynı anda çalıştığında global kilit bekler (yerel ölçümde 4m 16s duvar süresini doğrudan uzattı). | İçerik-adresli, değişmez (immutable) `~/.openbuild/src/<sha256>/` havuzu + atomik rename; okuma yolunda sıfır kilit. |
| **Worktree / Proje İzolasyonu** | Her repo ve Git worktree kendi `target/` ağacını oluşturur; `windows 0.62.2` (122.8 s) gibi crate'ler her worktree'de baştan derlenir. | Makine-geneli paylaşımlı **BLAKE3 AC + CAS**, `--remap-path-prefix` yol normalizasyonu ve NTFS Hardlink / CoW. |
| **Klasik Geri İzlemeli Çözümleyici** | Karmaşık sürüm çakışmalarında yavaş geri izleme; Cargo'nun kendisi de uzun vadede PubGrub'a geçmeyi hedefliyor. | Başlangıçtan itibaren **PubGrub** tabanlı, async HTTP/2 paralel metadata çekimli çözümleyici (`uv` modeli). |
| **Sınırsız Artımlı Önbellek Şişmesi** | `rustc` eski `incremental/<crate>-<hash>` oturumlarını silmez (OpenTaskbar'da 1.464 `dep-graph.bin`/`query-cache.bin` çifti = 38.06 GiB). | Yerleşik yaş/boyut kotası ve otomatik GC (`openbuild gc`); 10–20 GiB fiziksel bütçe. |
| **Seri/Sabit Zamanlayıcı & Linker** | Kritik yolu (`windows` vb.) özel olarak öne almaz; Windows'ta varsayılan `link.exe` yavaştır. | **Kritik-yol öncelikli DAG zamanlayıcı**, gerçek `.rmeta` pipelining ve varsayılan **`lld-link` / `mold`**. |
| **`libgit2` ve Senkron I/O** | Eski C `libgit2` yükü ve kısıtlı async paralellik. | Saf Rust **`gix` (gitoxide)** + tam async paralel indirme/açma. |

### 2.2 `uv` Mimarisinden Alınacak 5 Kanıtlanmış Tasarım Kararı
Python'da `pip`'i 10–100× geride bırakan `uv` mimarisinin Rust dünyasına doğrudan uyarlanabilen 5 çekirdek tekniği:
1. **PubGrub Çözümleyici:** Çakışma güdümlü kısıt yayılımı (CDCL benzeri) ile gereksiz geri izlemeyi ortadan kaldırır ve insanca okunur çakışma açıklamaları üretir.
2. **Paralel Async Metadata Çekimi:** Çözümleme sırasında ihtiyaç duyulan paketlerin sparse index kayıtlarını sırayla değil, eşzamanlı HTTP/2 istekleriyle toplu çeker.
3. **Küresel İçerik-Adresli Önbellek:** Bir paket veya derlenmiş `.rlib`/`.rmeta` makinede 1 kez üretilir, tüm projelere byte çoğaltmadan bağlanır.
4. **Hardlink / Copy-on-Write (CoW):** Windows'ta NTFS hardlink (veya ReFS CoW), macOS APFS'de `clonefile`, Linux Btrfs/XFS'te `FICLONE` ile milisaniyede proje dizinine yerleştirme.
5. **Tek Statik İkili:** Harici runtime veya daemon kurulumu gerektirmez.

### 2.3 Zorunlu Rust & Cargo Standart Protokolleri
OpenBuild'in sıfır uyumluluk kaybıyla çalışması için uyması gereken 6 açık spesifikasyon:
* **crates.io Sparse Index (`https://index.crates.io/`):** Rust 1.68'den beri standart olan HTTP tabanlı paket indeksi (1/2/3/4+ karakterli dizin hiyerarşisi + JSON satır formatı + `ETag`/`If-None-Match` önbellekleme).
* **`Cargo.toml` & `edition = "2024"` / `resolver = "3"`:** Rust 1.84+ ile gelen MSRV-farkında (`rust-version` uyumlu) bağımlılık çözümleyici ve workspace miras (`workspace = true`) kuralları.
* **`Cargo.lock` v3 ve v4:** Deterministik lockfile okuma/yazma (v4'teki URL encoding normalizasyonu dahil).
* **`build.rs` Protokolü (v1 `cargo:` ve v2 `cargo::`):** Rust 1.77+ `cargo::rustc-cfg`, `cargo::rustc-check-cfg`, `cargo::rustc-link-lib`, `cargo::rustc-link-search`, `cargo::rustc-env`, `cargo::rerun-if-changed`, `cargo::rerun-if-env-changed`, `cargo::warning`, `cargo::metadata` + tam `CARGO_*` ortam değişkenleri.
* **`rustc` Pipelining:** Kütüphane crate'i için `--emit=dep-info,metadata,link` çağrılırken `rustc`'nin JSON mesaj akışında (`--error-format=json`) `artifact` / `emit: metadata` bildirimi geldiği milisaniyede üst crate'in derlemesini başlatmak.
* **`rust-analyzer` Entegrasyonu (`rust-project.json`):** Buck2 ve Bazel'in kullandığı resmi `rust-project.json` (veya LSP `discoverProject` / `overrideCommand`) arayüzü ile IDE'de tam otomatik tamamlama, macro genişletme ve anlık hata gösterimi.

### 2.4 Temel Yapı Taşları (MIT / Apache-2.0 — Tekerleği Yeniden İcat Etmeden Hız)
| Görev | Önerilen Saf-Rust Yapı Taşı | Neden? |
| :--- | :--- | :--- |
| Sürüm Çözümleme | **`pubgrub`** | `uv` tarafından üretimde kanıtlanmış, Cargo ekibinin de hedeflediği algoritma. |
| Sparse / Git Registry İndeksi | **`tame-index`** (sans-io, ~3.9K SLoC) | Embark Studios üretimi; kendi async HTTP/2 istemcimizle kilitsiz entegre edilir. |
| Git Bağımlılıkları | **`gix` (gitoxide)** | C `libgit2` olmadan saf Rust, yüksek paralellik. |
| `cfg(...)` & Hedef Değerlendirme | **`cfg-expr`** / **`target-spec`** | Rust 1.100+ yerleşik hedefleri ve `rustc --print=cfg` özel hedefleri tam destekli. |
| İçerik Hash (AC/CAS) | **`blake3`** | SIMD (AVX2/NEON) ile GB/s hızında kriptografik parmak izi. |
| SemVer & TOML | **`semver`**, **`toml`** | Standart uyumlu, hızlı ayrıştırma. |

---

## 3. OpenBuild Workspace Mimarisi (`D:\projects\OpenBuild`)

10 temiz sorumluluk alanına ayrılmış modüler Rust workspace'i:

```text
OpenBuild/
├── Cargo.toml
└── crates/
    ├── openbuild-manifest/     # Cargo.toml, Cargo.lock (v3/v4), workspace mirası, config
    ├── openbuild-pkg/          # crates.io sparse index, paralel .crate indirici, gix git, vendor
    ├── openbuild-resolve/      # PubGrub çözümleyici, MSRV (resolver=3), feature unification, cfg()
    ├── openbuild-toolchain/    # rustc, rustup, MSVC SDK, lld-link/mold/ld64 keşfi & parmak izi
    ├── openbuild-buildscript/  # build.rs derleme/yürütme, CARGO_* env, cargo:: protokolü, cc/native
    ├── openbuild-cas/          # Küresel BLAKE3 AC + CAS, NTFS hardlink/ReFS CoW, Fail-Open, GC
    ├── openbuild-engine/       # Kritik-yol DAG zamanlayıcı, rustc pipelining, proc-macro, linker
    ├── openbuild-test/         # Paralel test koşucu (nextest modeli), doctest, test cache
    ├── openbuild-ide/          # rust-project.json üretici, openbuild metadata JSON, flycheck
    └── openbuild-cli/          # Tek statik ikili: new/init/add/fetch/check/build/run/test/gc/timings
```

---

## 4. Yapılacak Bütün Özelliklerin Eksiksiz Envanteri

Her özellik hedef olgunluk seviyesine göre etiketlenmiştir: **`[MVP]`** (ilk çalışan sürüm), **`[v1.0]`** (Cargo'nun tam günlük alternatifi), **`[v2.0]`** (ileri seviye/ekip ölçeği).

### K1. Proje Yaşam Döngüsü ve CLI Komutları
1. `openbuild new <ad>` (`--bin`, `--lib`, `--edition`) — Sıfırdan proje oluşturma `[v1.0]`
2. `openbuild init` — Mevcut dizinde proje başlatma `[v1.0]`
3. `openbuild add <crate>` (`--dev`, `--build`, `--features`, `--no-default-features`, `--git`, `--path`) `[v1.0]`
4. `openbuild remove <crate>` — Bağımlılık kaldırma ve lockfile güncelleme `[v1.0]`
5. `openbuild update` (`-p`, `--precise`, `--dry-run`) — Lockfile güncelleme `[v1.0]`
6. `openbuild fetch` (`--locked`, `--frozen`, `--offline`, `--target`) — Kilitsiz paralel bağımlılık indirme `[MVP]`
7. `openbuild check` (`--workspace`, `-p`, `--all-targets`, `--all-features`) — Hızlı tip/hata denetimi `[MVP]`
8. `openbuild build` (`--release`, `--profile`, `--target`, `--locked`, `--features`, `-j`) — Tam derleme `[MVP]`
9. `openbuild run` (`--bin`, `--example`, `-- <args>`) — Derle ve çalıştır `[MVP]`
10. `openbuild test` (`--workspace`, `-p`, filtre, `--no-run`, `--doc`, `--no-fail-fast`) `[v1.0]`
11. `openbuild bench` — Benchmark çalıştırma `[v2.0]`
12. `openbuild doc` (`--no-deps`, `--open`) — `rustdoc` entegrasyonu `[v2.0]`
13. `openbuild clean` (`-p`, `--release`, `--doc`) — Proje hedef temizliği `[MVP]`
14. `openbuild gc` (`--max-size`, `--max-age`, `--dry-run`) — Küresel CAS ve terk edilmiş incremental temizliği `[v1.0]`
15. `openbuild tree` (`-d`/`--duplicates`, `-i`/`--invert`, `-e features`, `--target`) `[MVP]`
16. `openbuild metadata` (`--format-version 1`) — Cargo uyumlu makine-okunur JSON `[v1.0]`
17. `openbuild timings` — Derleme süresi, kritik yol ve paralellik raporu (HTML + JSON) `[v1.0]`
18. `openbuild doctor` — Toolchain, linker, SDK, disk/CAS sağlığı ve ortam tanısı `[v1.0]`

### K2. Manifest, Workspace ve Yapılandırma
19. `Cargo.toml` tam ayrıştırma (edition 2015, 2018, 2021, 2024) `[MVP]`
20. Workspace desteği (`members`, `exclude`, `default-members`, glob desenleri) `[MVP]`
21. Workspace mirası (`workspace.package`, `workspace.dependencies`, `workspace.lints`) `[MVP]`
22. Otomatik hedef keşfi (`src/lib.rs`, `src/main.rs`, `src/bin/*`, `tests/*`, `examples/*`, `benches/*`, `build.rs`) `[MVP]`
23. Özel profil tanımları (`[profile.dev]`, `[profile.release]`, `[profile.dev.package."*"]`, özel `inherits` profilleri) `[MVP]`
24. `[patch.crates-io]`, `[patch.<url>]` ve `[replace]` desteği `[v1.0]`
25. `Cargo.lock` v3 ve v4 okuma/yazma (Cargo ile birebir uyumlu deterministik sıralama) `[MVP]`
26. `.cargo/config.toml` okuma (mevcut projeler için geçiş uyumluluğu) + `openbuild.toml` (ek OpenBuild ayarları) `[v1.0]`
27. `rust-toolchain.toml` okuma ve doğrulama `[v1.0]`
28. Alias desteği (`openbuild xtask` vb. özel komut yönlendirmeleri) `[v1.0]`

### K3. Paket Yönetimi ve Registry (Sıfır Cargo Bağımlılığı)
29. `crates.io` Sparse Index HTTP/2 istemcisi (`ETag` / `If-None-Match` önbellekli) `[MVP]`
30. Kilitsiz paralel `.crate` indirme, SHA-256 doğrulama ve paralel tar.gz açma `[MVP]`
31. Değişmez (immutable) küresel kaynak havuzu (`~/.openbuild/src/<sha256>/`) `[MVP]`
32. `gix` (saf Rust Git) ile `git` bağımlılıkları (`branch`, `tag`, `rev`, submodule desteği) `[MVP]`
33. `path` bağımlılıkları (göreli yol ve workspace içi çözümleme) `[MVP]`
34. Alternatif / özel şirket registry'leri ve kimlik doğrulama (`token` / credential provider) `[v1.0]`
35. `--offline` ve `--frozen` tam çevrimdışı mod `[MVP]`
36. `openbuild vendor` — Tüm bağımlılıkları yerel dizine paketleme `[v2.0]`
37. HTTP/HTTPS proxy ve özel TLS kök sertifikası desteği `[v1.0]`
38. Yanked (geri çekilmiş) sürüm uyarısı ve kuralları `[v1.0]`
39. Opsiyonel `~/.cargo` yerel önbelleğinden tek yönlü salt-okunur seed (varsa yeniden indirmeyi önler; zorunlu değil) `[v1.0]`

### K4. Bağımlılık ve Feature Çözümleyici
40. PubGrub tabanlı yüksek hızlı sürüm çözümleyici + anlaşılır çakışma izi `[MVP]`
41. Resolver v1, v2 (host/target feature ayrımı) ve v3 (`rust-version` MSRV-farkında çözümleme) `[MVP]`
42. Tam feature unification (`default`, `dep:foo`, `pkg/feat`, `pkg?/feat` zayıf bağımlılıklar) `[MVP]`
43. `dev-dependencies` ve `build-dependencies` doğru izolasyonu (normal build'de `dev-deps` feature sızıntısını önleme) `[MVP]`
44. `target.'cfg(...)'` ve hedef üçlüsü (`x86_64-pc-windows-msvc`, `i686-pc-windows-msvc`, `aarch64-pc-windows-msvc` vb.) değerlendiricisi `[MVP]`
45. Çift sürüm tespiti ve tekilleştirme raporlaması (`openbuild tree -d`) `[MVP]`

### K5. Toolchain, Hedef ve Linker Yönetimi
46. `rustc` keşfi (`PATH`, `RUSTC`, `rustup` aktif/override toolchain'leri — `rustup` olmadan da çalışır) `[MVP]`
47. `rustc -vV` ve `rustc --print=cfg` + `--print=sysroot` ile kesin derleyici parmak izi `[MVP]`
48. Windows MSVC + Windows SDK (`vswhere` / Registry / `LIB` / `INCLUDE`) otomatik keşfi `[MVP]`
49. Hızlı linker seçimi ve yapılandırması: Windows `lld-link` (varsayılan hızlı profil) / `link.exe`, Linux `mold`/`lld`, macOS `ld64` `[MVP]`
50. Cross-compilation hedef desteği (`x64`, `x86`, `ARM64`, `wasm32`) `[v1.0]`
51. Özel JSON target spec (`--target custom.json`) desteği `[v2.0]`
52. Alternatif arka uç desteği (dev modunda deneysel `rustc_codegen_cranelift` seçimi) `[v2.0]` — uygulandı: `--codegen-backend cranelift` (nightly + `rustc-codegen-cranelift` bileşeni)

### K6. Derleme Motoru, Zamanlayıcı ve Native C/C++
53. Deterministik Birim Grafiği (Unit Graph) oluşturma (`host` vs `target`, `lib`/`bin`/`proc-macro`/`build-script`) `[MVP]`
54. Gerçek `rustc` pipelining: `--emit=metadata` biter bitmez üst crate'leri başlatma `[MVP]`
55. Kritik-yol öncelikli zamanlayıcı (en ağır alt ağaçları — ör. `windows`, `gpui` — ilk sıraya alma) `[v1.0]`
56. Proc-macro crate'lerini host hedefi için `.dll`/`.so`/`.dylib` olarak derleyip `--extern` ile bağlama `[MVP]`
57. `build.rs` derleme, çalıştırma ve tüm `CARGO_*` ortam değişkenlerini sağlama `[MVP]`
58. `cargo:` ve `cargo::` çıktı yönergelerini eksiksiz işleme (`rustc-cfg`, `rustc-check-cfg`, `rustc-link-lib`, `rustc-link-search`, `rustc-env`, `rerun-if-changed`, `rerun-if-env-changed`, `links` üst/alt veri aktarımı) `[MVP]`
59. `cc` crate'i ve yerel C/C++ derlemeleriyle (`cl.exe` / `clang-cl` / `gcc`) tam uyum `[MVP]`
60. `RUSTFLAGS` / `CARGO_ENCODED_RUSTFLAGS` ve `target.*.rustflags` desteği `[MVP]`
61. Çoklu ajan / çoklu süreç eşzamanlılığında dinamik RAM/CPU çekirdek kotası (`CreateMemoryResourceNotification` / Job Object) `[v1.0]`
62. Renkli, temiz `rustc` tanı çıktısı + `--message-format=json` desteği `[MVP]`

### K7. Küresel AC/CAS, Parmak İzi ve Güvenli Depolama
63. **Action Cache (AC)** ve **Content-Addressed Storage (CAS)** kesin ayrımı `[MVP]`
64. BLAKE3 tabanlı tam aksiyon parmak izi (`rustc` sürümü + bayraklar + env + kaynak dosya içerikleri + üst crate `.rmeta` hash'leri + SDK/linker parmak izi) `[MVP]`
65. Cross-worktree yol normalizasyonu (`--remap-path-prefix`) ile 13+ worktree arasında %100 ortak anahtar `[MVP]`
66. **Fail-Open Güvenlik Kapısı:** Doğrulanamayan `dep-info`, gizli `include_bytes!`/`include_str!` bağımlılığı, yan etkili `build.rs` veya bilinmeyen `rustc` bayraklarında cache'i atlayıp güvenli derleme `[MVP]`
67. Atomik yazım (`.tmp.<pid>.<rand>` → fsync/rename) ile güç kesintisi veya `Ctrl+C` anında sıfır bozuk artifact `[MVP]`
68. Windows depolama: NTFS Hardlink + salt-okunur/Write-Deny koruma; farklı birimde otomatik kopya fallback; ReFS algılanırsa CoW (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) `[MVP]`
69. Linux/macOS depolama: Reflink (`FICLONE` / `clonefile`) → Hardlink → Copy hiyerarşisi `[v1.0]`
70. Artımlı derleme (`-C incremental`) oturum yönetimi ve terk edilmiş `dep-graph.bin`/`query-cache.bin` temizliği `[v1.0]`
71. Disk bütçesi politikası (LRU + yaş + maksimum GiB tavanı, ör. 15 GiB) `[v1.0]`
72. Opsiyonel zstd sıkıştırmalı soğuk CAS katmanı `[v2.0]`
73. Opsiyonel paylaşımlı Ağ / Uzak (Remote) HTTP/S3 CAS sunucusu (ekip ve CI paylaşımı) `[v2.0]`

### K8. Test ve Kod Kalitesi Motoru
74. Paralel süreç-izole test yürütücü (`cargo-nextest` modeli: her test izole süreçte, zaman aşımı ve yeniden deneme desteği) `[v1.0]`
75. İçerik-tabanlı test sonuç önbellekleme (değişmeyen test ikililerini tekrar çalıştırmadan geçme) `[v2.0]`
76. Doctest (`rustdoc --test`) desteği `[v1.0]`
77. `openbuild clippy` (`clippy-driver`) ve `openbuild fmt` (`rustfmt`) entegrasyonu `[v1.0]`

### K9. IDE ve Ekosistem Entegrasyonu
78. `openbuild ide rust-project` — `rust-analyzer` için tam `rust-project.json` üretimi (proc-macro `.dll` yolları ve `build.rs` `OUT_DIR` dahil) `[v1.0]`
79. `rust-analyzer` `overrideCommand` / flycheck uyumu (`openbuild check --message-format=json`) `[v1.0]`
80. GitHub Actions ve CI cache anahtarı entegrasyonu `[v1.0]`

### K10. Güvenlik, Doğruluk ve Denetim
81. Tüm indirilen `.crate` dosyalarında zorunlu SHA-256 doğrulaması `[MVP]`
82. `build.rs` ve proc-macro için isteğe bağlı izin listesi / ağ-erişim denetimi `[v2.0]`
83. Yerleşik lisans ve güvenlik açığı (RustSec) tarama kancası `[v2.0]`
84. Log ve tanı raporlarında sıfır credential / sıfır PII (otomatik yol ve gizli anahtar maskeleme) `[MVP]`

### K11. Tanı, Telemetri ve Benchmark
85. Crate bazlı derleme süresi, kritik yol ve paralellik grafiği (`openbuild timings`) `[v1.0]`
86. Crate bazlı disk ayak izi (Mantıksal vs Fiziksel, Exclusive vs Inclusive, sıfır çift sayım) `[v1.0]`
87. Cargo vs OpenBuild otomatik karşılaştırma benchmark kiti (soğuk, sıcak, çoklu-worktree) `[v1.0]`

### K12. Dağıtım ve Kullanıcı Deneyimi
88. Windows (`.exe`, WinGet/Scoop), Linux ve macOS için tek statik ikili dağıtımı `[v1.0]`
89. `openbuild self-update` `[v2.0]`
90. PowerShell, Bash, Zsh ve Fish kabuk tamamlama (completions) `[v1.0]`

---

## 5. Aşamalı Uygulama Yol Haritası (Roadmap)

Her faz, bir sonraki faza geçmeden önce **ölçülebilir bir çıkış kapısıyla** kapanır.

| Faz | Adı | Kapsam | Çıkış Kriteri (Doğrulama Kapısı) |
| :-: | :--- | :--- | :--- |
| **Faz 0** | **Temel İskelet & Sözleşmeler** | `D:\projects\OpenBuild` 10-crate workspace kurulumu, ortak hata/log/yapılandırma tipleri, CI & test altyapısı. | `cargo test --workspace` yeşil (bootstrap); mimari arayüzler sabit. |
| **Faz 1** | **Paket & Çözümleyici (Sıfır Cargo)** | `openbuild-manifest` + `openbuild-pkg` (sparse index, paralel `.crate`, `gix`) + `openbuild-resolve` (PubGrub, `Cargo.lock` v3/v4, feature unification, `cfg-expr`). | Cargo olmayan ortamda `openbuild fetch` ve `openbuild tree` ile gerçek bir çok-paketli projeyi çözüp indirmek ve Cargo ile birebir uyumlu `Cargo.lock` üretmek. |
| **Faz 2** | **Derleme Motoru (`rustc` + `build.rs` + Proc-Macro)** | `openbuild-toolchain` + `openbuild-buildscript` + `openbuild-engine` (`--emit=metadata` pipelining, `lld-link`/MSVC, `CARGO_*` + `cargo::` protokolü). | `openbuild build` ve `openbuild run` ile `serde` + `serde_json` + `build.rs` + proc-macro içeren gerçek bir Rust uygulamasını Cargo olmadan derleyip çalıştırmak. |
| **Faz 3** | **Küresel BLAKE3 AC/CAS + Fail-Open** | `openbuild-cas` (AC/CAS ayrımı, `--remap-path-prefix`, NTFS Hardlink + Write-Deny, atomik yazım, Fail-Open kapıları). | İki farklı Git worktree'de ardışık `openbuild build` çalıştırıldığında ikinci worktree'de 0 yeniden derleme + %100 doğru ikili (byte-eşit / test yeşil) + bozuk/eksik girdide Fail-Open testi PASS. |
| **Faz 4** | **Gerçek Dünya Stres Testi: OpenTaskbar** | OpenTaskbar'ın 10 workspace üyesi, `windows 0.62.2`, `gpui`/`plainui` (git dep), `embed-resource`, `cc` (`watchdog.c`, `updater.c`), x64 ve x86 profilleri. | **OpenTaskbar'ı Cargo kullanmadan `openbuild build --release` ile derlemek**; 2. worktree'de sıcak release ve tek-dosya dev süresini Cargo ile başa baş ölçmek. |
| **Faz 5** | **Tam Günlük Geliştirici Aracı (`v1.0`)** | `openbuild new/init/add/remove/update/test/gc/timings/metadata/doctor`, paralel test koşucu, otomatik GC (10–20 GiB bütçe), `rust-analyzer` (`rust-project.json` + flycheck), dinamik RAM/CPU kotası. | Bir geliştiricinin tüm günlük iş akışını (IDE + test + çoklu ajan + disk temizliği) yalnız `openbuild` ile sürdürebilmesi; 115 GiB → 10–20 GiB hedefinin doğrulanması. |
| **Faz 6** | **Çok Platformlu & Ekip Ölçeği (`v2.0`)** | Linux (`mold`, `FICLONE`) & macOS (`clonefile`), test sonuç önbellekleme, opsiyonel HTTP/S3 Remote CAS, `bench`/`doc`/`vendor`, `self-update`. | Windows + Linux + macOS CI yeşil; ekip/CI paylaşımlı remote cache çalışır durumda. |

---

## 6. Doğrulanmış Teknik Kaynaklar

* **Cargo Sparse Index Protokolü & API:** `https://index.crates.io/` ve `https://blog.rust-lang.org/inside-rust/2023/01/30/cargo-sparse-protocol/`
* **Cargo 2026 Vizyonu (`epage` — PubGrub, paylaşımlı önbellek, GC, fine-grained locking):** `https://epage.github.io/blog/2026/08/cargo-vision/`
* **Rust `pubgrub` Çözümleyici Crate'i (`uv` & Cargo hedefi):** `https://crates.io/crates/pubgrub`
* **`uv` Mimarisi (PubGrub, Global CAS, Hardlink/CoW, Async Client):** `https://medium.com/@simardeep.oberoi/uv-the-python-tool-that-should-have-existed-ten-years-ago-46ff611195ca`
* **Rust 2024 Edition & `resolver = "3"` (MSRV-aware):** `https://doc.rust-lang.org/edition-guide/rust-2024/cargo-resolver.html`
* **`tame-index` (Sans-IO Cargo Sparse/Git Registry İndeksi):** `https://crates.io/crates/tame-index`
* **`gix` / `gitoxide` (Saf Rust Git Motoru):** `https://github.com/gitoxidelabs/gitoxide`
* **`cfg-expr` ve `target-spec` (Hedef/Cfg Değerlendirme):** `https://docs.rs/cfg-expr` ve `https://guppy-rs.github.io/guppy/rustdoc/target_spec/`
* **`rust-analyzer` `rust-project.json` ve Non-Cargo Build Sistemi Entegrasyonu:** `https://rust-lang.github.io/rust-analyzer/project_model/project_json/index.html` ve `https://github.com/rust-lang/rust-analyzer/issues/13446`
