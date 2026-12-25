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



---

## Тесты v1.2: `cfgr init`, `exclude` и `cfgr tree`

### Генератор шаблонов (`cfgr init`)
- **T63:** `cfgr init` в директории `niri/` создает `.recipe.toml` с `target = "$XDG_CONFIG_HOME/niri"`, который валидно парсится в `Recipe`.
- **T64:** Повторный `cfgr init` без `--force` возвращает ошибку и не изменяет существующий файл; с `--force` перезаписывает его.
- **T65:** `cfgr init --profile work` создает `profiles/work.toml`, который валидно парсится в `Profile`.

### Исключения (`exclude`)
- **T66:** `exclude_packages = ["firefox"]` в дочернем профиле убирает унаследованный из `extends` пакет `firefox` из `Action::InstallPackages`.
- **T67:** `exclude_recipes = ["mako"]` убирает рецепт `mako` и его собственные пакеты из плана.
- **T68:** Универсальный CLI-флаг `-x mako` одновременно исключает и рецепт `mako`, и одноименный пакет `mako`.
- **T69:** Конфликт с жесткой зависимостью: `-x fish` при активном рецепте `yazi` (`depends_on = ["fish"]`) роняет фазу `Plan` с явной ошибкой.
- **T70:** Указание несуществующего имени в `-x unknown` не роняет `Plan`, но добавляет предупреждение `[WARN]`.

### Дерево зависимостей (`cfgr tree`)
- **T71:** `cfgr tree work` корректно рендерит иерархию профилей, рецептов и пакетов без каких-либо изменений на диске.
- **T72:** Ромбовидная зависимость (два профиля/рецепта тянут `fish`) раскрывается один раз полностью, а повторное вхождение помечается `(*)`.
- **T73:** Узлы, отфильтрованные через `exclude_*` или `-x`, отображаются в дереве с пометкой `[excluded]`.



---

## Тесты v1.3 (Спринт 9): `[deps]`, очистка и префиксы

> **Примечание:** Тесты **T55–T59** (и более ранние тесты на `requires.bins`) удаляются вместе с выпиленным функционалом.

### Модель `[deps]` и `cfgr init`
- **T74:** Парсинг `.recipe.toml` с секцией `[deps]` (`packages`, `recipes`, `files`) корректно заполняет `Recipe.deps`; пустой файл по-прежнему валиден.
- **T75:** `[deps].files` проверяется на фазе `Plan` с раскрытием `env`; отсутствующий файл роняет `Plan` с понятной ошибкой.
- **T76:** `cfgr init` генерирует шаблон с секцией `[deps]` (без `depends_on` и `requires`), который валидно парсится.

### Типизированный `--exclude` и конфликты
- **T77:** `-x cfg:mako` исключает только рецепт `mako`, оставляя `pkg:mako` в `Action::InstallPackages`.
- **T78:** `-x pkg:mako` исключает только пакет `mako`, оставляя линковку рецепта `mako`.
- **T79:** `-x cfg:fish` при активном рецепте `yazi` (`[deps].recipes = ["fish"]`) роняет `Plan` с ошибкой конфликта зависимостей.

### Префиксы в `cfgr tree`
- **T80:** `cfgr tree work` выводит профили как `@work`, рецепты как `cfg:yazi`, пакеты как `pkg:yazi` и проверки файлов как `file:...`.
- **T81:** При совпадении имени рецепта и пакета (`yazi`) в дереве однозначно различимы `cfg:yazi` и `pkg:yazi`, а при `-x pkg:yazi` пометка `[excluded]` ставится только на `pkg:yazi`.



---

## Тесты v1.4 (Спринт 10): `PackageSpec` (`cargo` и `git`)

### Парсинг и дедупликация (`model.rs`, `planner.rs`)
- **T82:** Массив `packages` со смешанными элементами (строка, inline-таблица `cargo`, inline-таблица `git`) валидно парсится в `Vec<PackageSpec>`.
- **T83:** Одинаковые `PackageSpec` с одним `name` из разных рецептов/профилей дедуплицируются в одно действие; конфликтные спецификации с одним `name` (разные URL или тип провайдера) роняют фазу `Plan`.

### Порядок в плане и идемпотентность
- **T84:** В `Vec<Action>` системный батч `Action::InstallSystemPackages` всегда стоит строго раньше `Action::InstallCargo` и `Action::InstallGit`, а те — раньше линковки и хуков.
- **T85:** Если целевой бинарник `Cargo`- или `Git`-пакета уже существует в `$PATH` (или `~/.cargo/bin`), соответствующее действие не добавляется в план (нет лишней пересборки).
- **T86:** Если в `Cargo`-спецификации не задано поле `bin`, для проверки наличия используется `name`; если задано — используется `bin`.

### Исключения, дерево и `state.toml`
- **T87:** `-x pkg:herdr` (и `-x herdr`) исключает `Cargo`/`Git`-пакет по полю `name` и помечает его `[excluded]` в `cfgr tree`.
- **T88:** `cfgr tree` отображает провайдера для несистемных пакетов: `pkg:herdr (cargo)` и `pkg:mytool (git)`.
- **T89:** `cfgr doctor` не включает `cargo`/`git`-пакеты в сравнение с `pacman -Qqe`; `cfgr remove --purge-packages` не передает их системному пакетному менеджеру.



---

## Тесты v1.4.1 (Спринт 10.1): `PackageSpec.setup`, порядок выполнения и pre-flight

### Парсинг и порядок (`model.rs`, `planner.rs`)
- **T90:** Массив `packages` со всеми четырьмя формами (`"ripgrep"`, `{ name = "rustup", setup = ["..."] }`, `cargo`, `git`) корректно парсится без конфликтов в `#[serde(untagged)]`.
- **T91:** Строгий порядок фаз в `Vec<Action>`: `InstallSystemPackages` -> `RunPackageSetup` -> `InstallCargo` / `InstallGit` -> `Symlink` / `RunHook`.
- **T92:** Сохранение топологического порядка: при `work` -> `extends = ["rust"]` действия `RunPackageSetup` из `rust` всегда идут строго раньше `RunPackageSetup` из `work`, а команды внутри `setup = [c1, c2]` сохраняют исходный порядок (проверять на нескольких прогонах).
- **T93:** Если системный пакет уже установлен (`filter_installed()` вернул его), но в `state.toml` нет `setup_done = true`, `Action::RunPackageSetup` всё равно добавляется в план; после успешного выполнения и записи `setup_done = true` повторный `Plan` его пропускает.

### Pre-flight проверки провайдеров
- **T94:** В плане есть `InstallCargo`, `cargo --version` падает, в плане нет ни `rust`, ни `rustup` → ошибка на фазе `Plan`.
- **T95:** В плане есть `InstallCargo`, `cargo --version` падает, в плане указан голый `"rustup"` (без `setup`) → ошибка на фазе `Plan`.
- **T96:** В плане есть `InstallCargo`, `cargo --version` падает, в плане есть `{ name = "rustup", setup = ["rustup default stable"] }` (или `"rust"`) → `Plan` проходит успешно.
- **T97:** В плане есть `InstallGit`, `git` отсутствует в `$PATH` и не входит в `InstallSystemPackages` → ошибка на фазе `Plan`; при наличии `"git"` в `InstallSystemPackages` → `Plan` проходит.

### Исключения и дерево
- **T98:** `-x pkg:rustup` удаляет из плана и `rustup`, и его `RunPackageSetup`; если при этом в плане остался `InstallCargo` при нерабочем локальном `cargo`, срабатывает ошибка pre-flight на фазе `Plan`.
- **T99:** `cfgr tree` отображает пакет с блоком `setup` как `pkg:rustup (+setup)`.

