# TESTS.md — Матрица граничных и инвариантных тестов `cfgr`

Все тесты обязаны быть **изолированными**:
* Файловая система: только через `tempfile::TempDir`.
* Переменные окружения: только через mock `EnvProvider` (`HashMap<String, String>`), без мутации глобального `std::env`.
* Интерактив: через mock `ConflictResolver`.

---

## Раздел 1: Резолв путей и переменных окружения (`env.rs`)

| ID | Сценарий | Вход (`input` + `env`) | Ожидаемый результат |
| :--- | :--- | :--- | :--- |
| `ENV-01` | Базовая тильда | `~/foo`, `HOME=/home/u` | `Ok("/home/u/foo")` |
| `ENV-02` | Одиночная тильда | `~`, `HOME=/home/u` | `Ok("/home/u")` |
| `ENV-03` | Тильда в середине пути (не должна раскрываться) | `/tmp/~backup`, `HOME=/home/u` | `Ok("/tmp/~backup")` |
| `ENV-04` | Отсутствует `HOME` при наличии `~` | `~/foo`, `env={}` | `Err(EnvError::MissingHome)` |
| `ENV-05` | Простая переменная `$VAR` | `$CARGO_HOME/config.toml`, `CARGO_HOME=/opt/cargo` | `Ok("/opt/cargo/config.toml")` |
| `ENV-06` | Фигурные скобки `${VAR}` вплотную к тексту | `${BASE}_dir/file`, `BASE=/tmp/app` | `Ok("/tmp/app_dir/file")` |
| `ENV-07` | Несколько переменных в одном пути | `$A/$B/${C}`, `A=/a, B=b, C=c` | `Ok("/a/b/c")` |
| `ENV-08` | **Граничный:** неизвестная переменная (запрет тихой пустой строки) | `$UNKNOWN/file`, `env={}` | `Err(EnvError::UndefinedVar("UNKNOWN"))` |
| `ENV-09` | XDG-фоллбэк, если переменная не задана | `$XDG_CONFIG_HOME/niri`, `HOME=/home/u` | `Ok("/home/u/.config/niri")` |
| `ENV-10` | XDG-переопределение, если переменная задана | `$XDG_CONFIG_HOME/niri`, `HOME=/home/u, XDG_CONFIG_HOME=/custom` | `Ok("/custom/niri")` |
| `ENV-11` | Все 4 XDG-фоллбэка (`CONFIG`, `DATA`, `CACHE`, `STATE`) | `HOME=/h`, XDG не заданы | `/h/.config`, `/h/.local/share`, `/h/.cache`, `/h/.local/state` |
| `ENV-12` | XDG-фоллбэк при пустом `HOME` | `$XDG_CONFIG_HOME/a`, `env={}` | `Err(EnvError::MissingHome)` |

---

## Раздел 2: Парсинг моделей и Discovery (`model.rs`, `discovery.rs`)

| ID | Сценарий | Вход | Ожидаемый результат |
| :--- | :--- | :--- | :--- |
| `MOD-01` | Пустой `.recipe.toml` | `""` | Валидный `Recipe` со всеми дефолтами (`target: None`, `links: empty`, `depends_on: empty`) |
| `MOD-02` | Переопределение `target` (`minvim`) | `target = "$XDG_CONFIG_HOME/nvim"` | `target == Some("$XDG_CONFIG_HOME/nvim")` |
| `MOD-03` | `LinkSpec::Simple` (строка) | `[links]\n"config.toml" = "$CARGO_HOME/config.toml"` | `LinkSpec::Simple("$CARGO_HOME/config.toml")` |
| `MOD-04` | `LinkSpec::Detailed` (объект с `mode = "copy"`) | `[links]\n"a" = { dst = "/b", mode = "copy" }` | `LinkSpec::Detailed { dst: "/b", mode: LinkMode::Copy }` |
| `MOD-05` | `LinkSpec::Detailed` без `mode` (дефолт = `symlink`) | `[links]\n"a" = { dst = "/b" }` | `LinkSpec::Detailed { dst: "/b", mode: LinkMode::Symlink }` |
| `MOD-06` | Смешанные `Simple` и `Detailed` в одном `[links]` | Оба формата в одной таблице | Оба распарсены корректно |
| `MOD-07` | Битый TOML | `target = [unclosed` | `Err(...)` |
| `DSC-01` | Игнорирование папок без `.recipe.toml` | `root/a/.recipe.toml`, `root/b/file.txt` | Найдена только папка `a` |
| `DSC-02` | Игнорирование файлов в корне (`cfgr.toml`, `README.md`) | Файлы рядом с папками | Не вызывают ошибку, игнорируются |
| `DSC-03` | Глубина строго 1 (вложенный `.recipe.toml` не сканируется) | `root/a/.recipe.toml`, `root/a/sub/.recipe.toml` | Найдена только папка `a` |

---

## Раздел 3: Граф зависимостей и топологическая сортировка (`planner.rs`)

| ID | Сценарий | Граф (`depends_on`) | Ожидаемый результат / Инвариант |
| :--- | :--- | :--- | :--- |
| `DAG-01` | Линейная цепочка | `A -> B -> C`, выбрано `[A]` | `[C, B, A]` |
| `DAG-02` | Ромб (Diamond dependency) | `A -> [B, C]`, `B -> [D]`, `C -> [D]`, выбрано `[A]` | `D` ровно 1 раз и строго раньше `B` и `C`; `A` строго последний |
| `DAG-03` | Прямой цикл (2 узла) | `A -> B`, `B -> A`, выбрано `[A]` | `Err(PlanError::CyclicDependency(_))` |
| `DAG-04` | Самоцикл (1 узел) | `A -> A`, выбрано `[A]` | `Err(PlanError::CyclicDependency(_))` |
| `DAG-05` | Цикл из 3 узлов | `A -> B -> C -> A`, выбрано `[A]` | `Err(PlanError::CyclicDependency(_))` |
| `DAG-06` | Отсутствующая зависимость (Fail-Fast) | `A -> Ghost` (`Ghost` нет в `all_recipes`) | `Err(PlanError::MissingRecipe("Ghost"))` |
| `DAG-07` | Отсутствующий выбранный рецепт | Выбрано `["mako"]`, но у `mako` нет `.recipe.toml` | `Err(PlanError::MissingRecipe("mako"))` |
| `DAG-08` | Дубликаты во входном списке | Выбрано `["A", "A", "B"]` | Каждый рецепт присутствует в плане ровно 1 раз |

---

## Раздел 4: `requires` и сверка с ФС (`planner.rs`)

| ID | Сценарий | Предусловие | Ожидаемый результат |
| :--- | :--- | :--- | :--- |
| `REQ-01` | Агрегация всех ошибок `requires` | Рецепт A требует несуществующий бинарник `foo_bin_xyz`, рецепт B требует несуществующий файл `/no/such/file` | `Err(vec)` длиной 2 (обе ошибки возвращены разом, ФС не тронута) |
| `REQ-02` | `requires.paths` раскрывает `env` | `paths = ["$XDG_CONFIG_HOME/fish/yy.fish"]`, файл существует | `Ok(())` |
| `FS-01` | Чистая установка (цель не существует) | `dst` отсутствует | `Action::Symlink` (или `Action::Copy`) |
| `FS-02` | Идемпотентность (уже наш правильный симлинк) | `dst` — симлинк на `src` | `Action::Skip` |
| `FS-03` | Конфликт двух своих рецептов (`minvim` vs `litex`) | `dst` — симлинк на `configs_root/minvim`, ставим `litex` | `Action::Conflict { kind: OwnedByOtherRecipe("minvim"), .. }` |
| `FS-04` | Конфликт с чужим симлинком | `dst` — симлинк на `/tmp/other` | `Action::Conflict { kind: ForeignSymlink("/tmp/other"), .. }` |
| `FS-05` | Конфликт с реальным файлом/папкой | `dst` — обычный файл или директория | `Action::Conflict { kind: RealFileOrDir, .. }` |
| `FS-06` | Конфликт с битым симлинком | `dst` — симлинк на несуществующий путь | `Action::Conflict { kind: BrokenSymlink(_), .. }` |
| `FS-07` | Инвариант Read-Only для `build_plan` | Любой сценарий планирования | Снимок ФС до и после `build_plan` абсолютно идентичен |

---

## Раздел 5: Исполнитель, `state.toml`, конфликты и откат (`executor.rs`, `state.rs`)

| ID | Сценарий | Действие | Ожидаемый результат |
| :--- | :--- | :--- | :--- |
| `EXE-01` | Автосоздание родительских директорий | `dst = /tmp/a/b/c/conf` (`a/b/c` не существует) | Директории созданы, симлинк создан, `state.toml` обновлен |
| `EXE-02` | Режим `Copy` (файл и директория) | `mode = Copy` | `dst` — реальная копия (не симлинк), содержимое совпадает с `src` |
| `EXE-03` | Конфликт -> `BackupAndReplace` | На `dst` лежит реальный файл `"old"`, резолвер возвращает `BackupAndReplace` | `"old"` перенесен в `backup`, на `dst` стоит симлинк, путь бэкапа записан в `state.toml` |
| `EXE-04` | Конфликт -> `Skip` | Резолвер возвращает `Skip` | Старый файл на `dst` не тронут |
| `EXE-05` | Конфликт -> `Abort` | Резолвер возвращает `Abort` | Выполнение немедленно остановлено, возвращена ошибка отмены |
| `EXE-06` | Откат (`remove`) с восстановлением бэкапа | `apply` с бэкапом -> `remove` | Симлинк удален, файл `"old"` вернулся на `dst`, запись удалена из `state.toml` |
| `EXE-07` | Откат (`remove`) для `reversible = false` без `--force` | Рецепт содержит `shell`-хук | `Err(ExecError::NotReversible(_))`, файлы не удалены |
| `EXE-08` | Откат (`remove`) для `reversible = false` с `--force` | `force = true` | Управляемые файлы удалены, запись удалена из `state.toml` |
| `STA-01` | Атомарность записи `state.toml` | `save_state_atomic` -> `load_state` | Round-trip без потерь данных, временный файл не остается в директории |

---

## Раздел 6: Декларативные хуки (`hooks.rs`)

| ID | Сценарий | Действие | Ожидаемый результат |
| :--- | :--- | :--- | :--- |
| `HOK-01` | `ensure_dir` идемпотентен | Два последовательных вызова на один путь | Оба `Ok`, директория существует |
| `HOK-02` | `chmod` выставляет права | `chmod { path, mode: "755" }` | `metadata().permissions().mode() & 0o777 == 0o755` |
| `HOK-03` | `git_clone` на уже существующую папку (`update = false`) | Папка `dst` уже существует | Пропускается (`HookOutcome::Skipped`), не падает |
| `HOK-04` | `shell` дефолтный `cwd` | `cwd: None`, команда `pwd` | Выполняется в директории самого рецепта (`recipe_dir`) |
| `HOK-05` | `shell` кастомный `cwd` с `env` | `cwd: Some("$XDG_CONFIG_HOME")` | Выполняется в раскрытом `XDG_CONFIG_HOME` |
| `HOK-06` | Расчет `reversible` | Рецепт только с `ensure_dir`/`chmod` vs рецепт с `shell` | `true` для первого, `false` для второго |

---

## Раздел 7: Профили (`cfgr.toml`) и `status`

| ID | Сценарий | Вход | Ожидаемый результат |
| :--- | :--- | :--- | :--- |
| `PRF-01` | Наследование профилей | `base = ["fish"]`, `desktop = ["base", "niri"]` | `expand_profile("desktop")` -> `["fish", "niri"]` |
| `PRF-02` | Ромбовидное наследование профилей | `a = ["x"]`, `b = ["a"]`, `c = ["a"]`, `d = ["b", "c"]` | `["x"]` без дубликатов |
| `PRF-03` | Цикл в профилях | `a = ["b"]`, `b = ["a"]` | `Err(PlanError::CyclicProfile(_))` |
| `PRF-04` | Несуществующий рецепт внутри профиля | `base = ["fish", "ghost"]` | `Err(PlanError::MissingRecipe("ghost"))` |
| `STS-01` | `cfgr status` детектирует дрейф | После `apply` вручную удалить один симлинк и сломать второй | `status` возвращает `Missing` для первого и `BrokenSymlink` для второго |

---

## Тесты v1.1: Profiles, PackageManager, `VerifyBins` и `doctor`

### Профили (`profiles/*.toml`)
- **T49:** Загрузка `profiles/desktop.toml` с `extends = ["base"]` объединяет `recipes` и `packages` без дубликатов.
- **T50:** Цикл в `extends` (`a.toml -> b.toml -> a.toml`) вызывает ошибку на фазе `Plan` с указанием цепочки.
- **T51:** Указание несуществующего профиля в `extends` или `--profile` вызывает ошибку на фазе `Plan`.

### Детект и батчинг пакетов (`pkg.rs` + `planner.rs`, через mock `PackageManager`)
- **T52:** `CFGR_PKG_MANAGER` имеет приоритет над автодетектом; несуществующий бинарник в `CFGR_PKG_MANAGER` роняет `Plan`.
- **T53:** 5 рецептов + профиль с пересекающимися `packages` генерируют ровно **один** `Action::InstallPackages` с дедуплицированным списком недостающих пакетов, стоящий первым в `Vec<Action>`.
- **T54:** Если все пакеты уже возвращены в `filter_installed()`, `Action::InstallPackages` в план не добавляется.

### Взаимодействие `requires.bins` и `missing_pkgs`
- **T55:** Бинарника нет в `$PATH`, `missing_pkgs` пуст → ошибка `MissingBinary` на фазе `Plan`.
- **T56:** Бинарника нет в `$PATH`, `check_provides()` вернул `BinCheck::Provided` → `Plan` проходит без `VerifyBins`.
- **T57:** Бинарника нет в `$PATH`, `check_provides()` вернул `BinCheck::NotProvided` → ошибка на фазе `Plan`.
- **T58:** Бинарника нет в `$PATH`, `check_provides()` вернул `BinCheck::Unknown` → в план добавляется `Action::VerifyBins` строго после `Action::InstallPackages` и до любых `Symlink`/`RunHook`.
- **T59:** `Executor` на `Action::VerifyBins` прерывает выполнение с ошибкой до запуска хуков, если бинарник так и не появился в `$PATH`.

### State refcounting и `cfgr doctor`
- **T60:** Пакет, уже установленный в системе до `cfgr apply`, записывается с `owned = false` и игнорируется при `--purge-packages`.
- **T61:** Два рецепта (`minvim` и `litex`) требуют `neovim`; `cfgr remove minvim --purge-packages` не удаляет `neovim`, пока активен `litex`.
- **T62:** `cfgr doctor` возвращает точную разность `list_explicit() \ declared_packages` (транзитивные зависимости не попадают в вывод).

