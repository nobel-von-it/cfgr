# TASKS.md — Архитектура и план реализации `cfgr` (MVP)

## 1. Архитектура приложения

### Поток данных (Pipeline)
```text
CLI (clap) + cfgr.toml (профили)
       │
       ▼
  [Discovery] ──► Сканирование корневой папки -> HashMap<String, RecipeEntry>
       │
       ▼
   [Planner]  ──► 1. Резолв профилей и depends_on (DAG + Toposort)
   (Read-Only)    2. Раскрытие env во всех путях и хуках
                  3. Проверка requires (бинарники в PATH, файлы)
                  4. Сверка с ФС и state.toml -> Vec<Action>
       │
       ├── (--dry-run) ──► Печать плана и выход
       ▼
  [Executor]  ──► Выполнение Vec<Action> (symlink, copy, hooks)
                  Интерактивный резолв конфликтов через inquirers
       │
       ▼
   [State]    ──► Атомарная запись $XDG_STATE_HOME/cfgr/state.toml
```

### Структура модулей (`src/`)
* `main.rs` — точка входа, инициализация CLI, склейка пайплайна, форматирование вывода.
* `cli.rs` — определение команд и аргументов (`clap`).
* `env.rs` — `EnvProvider`, раскрытие `~`, `$VAR`, `${VAR}`, XDG-фоллбэки.
* `model.rs` — структуры `Recipe`, `LinkSpec`, `LinkMode`, `Requires`, `Hook`, `GlobalConfig`, `State`.
* `discovery.rs` — поиск `.recipe.toml` в корневой директории конфигов.
* `planner.rs` — граф зависимостей, топологическая сортировка, валидация `requires`, генерация `Vec<Action>`.
* `executor.rs` — применение `Vec<Action>`, бэкапы, интерактивное разрешение конфликтов, откат (`remove`).
* `hooks.rs` — реализация встроенных хуков (`git_clone`, `ensure_dir`, `chmod`, `systemd_enable`, `shell`).
* `state.rs` — чтение и атомарная запись `state.toml`, проверка `status`.

---

## 2. Детальный план спринтов

### Спринт 1: Фундамент, модели данных и резолв путей
**Цель:** Базовый каркас, надежный парсинг `.recipe.toml` и безопасное раскрытие переменных окружения.

#### Задачи и сигнатуры
1. **Инициализация проекта:**
   * Подключить: `clap` (derive), `serde` (derive), `toml`, `thiserror`, `anyhow`, `inquirers`.
   * В `[dev-dependencies]`: `tempfile`.

2. **`src/env.rs`:**
   ```rust
   pub trait EnvProvider {
       fn get(&self, key: &str) -> Option<String>;
   }
   pub struct SystemEnv;

   #[derive(Debug, thiserror::Error, PartialEq, Eq)]
   pub enum EnvError {
       #[error("Undefined environment variable: {0}")]
       UndefinedVar(String),
       #[error("Cannot resolve home directory (~)")]
       MissingHome,
   }

   /// Раскрывает `~`, `$VAR`, `${VAR}` с учетом XDG-фоллбэков.
   pub fn expand_path(input: &str, env: &dyn EnvProvider) -> Result<PathBuf, EnvError>;
   ```

3. **`src/model.rs`:**
   ```rust
   #[derive(Debug, Clone, Deserialize, Default)]
   #[serde(default)]
   pub struct Recipe {
       pub target: Option<String>,
       pub links: HashMap<String, LinkSpec>,
       pub depends_on: Vec<String>,
       pub requires: Requires,
       pub prehook: Vec<Hook>,
       pub posthook: Vec<Hook>,
   }

   #[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
   #[serde(untagged)]
   pub enum LinkSpec {
       Simple(String),
       Detailed {
           dst: String,
           #[serde(default)]
           mode: LinkMode,
       },
   }

   #[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
   #[serde(rename_all = "lowercase")]
   pub enum LinkMode {
       #[default]
       Symlink,
       Copy,
   }

   #[derive(Debug, Clone, Deserialize, Default)]
   #[serde(default)]
   pub struct Requires {
       pub binaries: Vec<String>,
       pub paths: Vec<String>,
   }
   ```
   *(Структуру `Hook` заложить заглушкой или сразу полным enum — см. Спринт 4).*

4. **`src/discovery.rs`:**
   ```rust
   pub struct RecipeEntry {
       pub name: String,
       pub source_dir: PathBuf,
       pub recipe: Recipe,
   }

   /// Сканирует `root` (глубина 1). Игнорирует папки без `.recipe.toml`.
   pub fn discover_recipes(root: &Path) -> Result<HashMap<String, RecipeEntry>, DiscoveryError>;
   ```

5. **CLI (временно):** команда `cfgr list` — выводит найденные рецепты и их вычисленные целевые пути.

**DoD:** Проходят все тесты разделов 1 и 2 из `TESTS.md`. `cfgr list` работает на реальной директории конфигов.

---

### Спринт 2: Планировщик, граф зависимостей и `--dry-run`
**Цель:** Чистая read-only фаза `Plan`, возвращающая плоский список действий.

#### Задачи и сигнатуры
1. **`src/planner.rs` — типы действий и конфликтов:**
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq)]
   pub enum ConflictKind {
       OwnedByOtherRecipe(String), // Симлинк ведет в другой рецепт внутри configs_root
       ForeignSymlink(PathBuf),    // Симлинк ведет куда-то наружу
       RealFileOrDir,              // Реальный файл или папка
       BrokenSymlink(PathBuf),     // Битый симлинк
   }

   #[derive(Debug, Clone, PartialEq, Eq)]
   pub enum Action {
       RunPreHook { recipe: String, hook: ResolvedHook },
       Symlink { recipe: String, src: PathBuf, dst: PathBuf },
       Copy { recipe: String, src: PathBuf, dst: PathBuf },
       Skip { recipe: String, dst: PathBuf, reason: String },
       Conflict { recipe: String, src: PathBuf, dst: PathBuf, mode: LinkMode, kind: ConflictKind },
       RunPostHook { recipe: String, hook: ResolvedHook },
   }
   ```

2. **Основные функции `src/planner.rs`:**
   ```rust
   /// Строит DAG по `depends_on`, проверяет наличие всех зависимостей и отсутствие циклов.
   /// Возвращает имена рецептов в порядке установки (зависимости раньше зависимых).
   pub fn resolve_order(
       selected: &[String],
       all_recipes: &HashMap<String, RecipeEntry>,
   ) -> Result<Vec<String>, PlanError>;

   /// Проверяет `requires` для всех рецептов в плане. Собирает ВСЕ ошибки сразу.
   pub fn validate_requires(
       ordered: &[String],
       all_recipes: &HashMap<String, RecipeEntry>,
       env: &dyn EnvProvider,
   ) -> Result<(), Vec<RequireError>>;

   /// Главная функция планирования (read-only).
   pub fn build_plan(
       selected: &[String],
       configs_root: &Path,
       default_target_dir: &Path,
       all_recipes: &HashMap<String, RecipeEntry>,
       state: &State,
       env: &dyn EnvProvider,
   ) -> Result<Vec<Action>, PlanError>;
   ```

3. **CLI:** `cfgr apply <recipes...> --dry-run` — печатает отформатированный план действий.

**DoD:** Проходят все тесты разделов 3 и 4 из `TESTS.md`. `--dry-run` на реальных конфигах корректно классифицирует `Skip`, `Symlink`, `Copy` и `Conflict`.

---

### Спринт 3: Исполнитель, `state.toml`, конфликты и откат
**Цель:** Реальное применение плана, учет состояния, интерактивное разрешение конфликтов и команда `remove`.

#### Задачи и сигнатуры
1. **`src/state.rs`:**
   ```rust
   #[derive(Debug, Clone, Serialize, Deserialize, Default)]
   pub struct State {
       pub installed: HashMap<String, InstalledRecipe>,
   }

   #[derive(Debug, Clone, Serialize, Deserialize)]
   pub struct InstalledRecipe {
       pub reversible: bool,
       pub entries: Vec<InstalledEntry>,
   }

   #[derive(Debug, Clone, Serialize, Deserialize)]
   pub struct InstalledEntry {
       pub src: PathBuf,
       pub dst: PathBuf,
       pub mode: LinkMode,
       pub backup: Option<PathBuf>,
   }

   pub fn load_state(path: &Path) -> Result<State, StateError>;
   pub fn save_state_atomic(path: &Path, state: &State) -> Result<(), StateError>;
   ```

2. **`src/executor.rs`:**
   ```rust
   pub enum ConflictResolution {
       BackupAndReplace,
       Overwrite,
       Skip,
       Abort,
   }

   /// Абстракция для подмены интерактива в тестах.
   pub trait ConflictResolver {
       fn resolve(&self, action: &Action) -> Result<ConflictResolution, ExecError>;
   }
   pub struct InteractiveResolver; // Проверяет stdin().is_terminal(), вызывает inquirers

   pub fn execute_plan(
       plan: &[Action],
       state: &mut State,
       backup_root: &Path,
       resolver: &dyn ConflictResolver,
   ) -> Result<(), ExecError>;

   pub fn remove_recipes(
       names: &[String],
       state: &mut State,
       force: bool,
   ) -> Result<(), ExecError>;
   ```

3. **CLI:** `cfgr apply <recipes...>` (без `--dry-run`) и `cfgr remove <recipes...> [--force]`.

**DoD:** Проходят все тесты раздела 5 из `TESTS.md`. Полный цикл `apply -> apply (skip) -> conflict (backup) -> remove (restore)` работает без потерь данных.

---

### Спринт 4: Декларативные хуки
**Цель:** Реализовать идемпотентные встроенные хуки и аварийный `shell`.

#### Задачи и сигнатуры
1. **`src/model.rs` (обновление `Hook`):**
   ```rust
   #[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
   #[serde(tag = "action", rename_all = "snake_case")]
   pub enum Hook {
       GitClone { repo: String, dst: String, #[serde(default)] update: bool },
       EnsureDir { path: String },
       Chmod { path: String, mode: String },
       SystemdEnable { unit: String, #[serde(default = "default_true")] user: bool },
       Shell { cmd: String, cwd: Option<String> },
   }
   ```

2. **`src/hooks.rs`:**
   ```rust
   /// Раскрывает все env-переменные внутри путей хука на фазе Plan.
   pub fn resolve_hook(hook: &Hook, recipe_dir: &Path, env: &dyn EnvProvider) -> Result<ResolvedHook, EnvError>;

   /// Выполняет хук идемпотентно.
   pub fn run_hook(hook: &ResolvedHook) -> Result<HookOutcome, HookError>;

   /// Возвращает false, если среди хуков есть `Shell` (недетерминированное действие).
   pub fn is_recipe_reversible(recipe: &Recipe) -> bool;
   ```

**DoD:** Проходят все тесты раздела 6 из `TESTS.md`. Рецепт `tmux` с `git_clone` (TPM) и `shell` (установка плагинов) проходит повторный `apply` без ошибок.

---

### Спринт 5: Профили (`cfgr.toml`), интерактивный UX и `status`
**Цель:** Завершить MVP удобным повседневным интерфейсом.

#### Задачи и сигнатуры
1. **`src/model.rs` (`cfgr.toml`):**
   ```rust
   #[derive(Debug, Clone, Deserialize, Default)]
   #[serde(default)]
   pub struct GlobalConfig {
       pub default_target_dir: Option<String>,
       pub profiles: HashMap<String, Vec<String>>,
   }
   ```
2. **Резолв профилей (`src/planner.rs`):**
   ```rust
   /// Раскрывает профиль с поддержкой наследования и детектом циклов.
   pub fn expand_profile(
       profile_name: &str,
       profiles: &HashMap<String, Vec<String>>,
       all_recipes: &HashMap<String, RecipeEntry>,
   ) -> Result<Vec<String>, PlanError>;
   ```
3. **Команда `cfgr status` (`src/state.rs`):**
   * Сверка записей в `state.toml` с реальной ФС (`Ok`, `Missing`, `ModifiedTarget`, `BrokenSymlink`).
4. **Интерактивный `cfgr apply`:**
   * Без аргументов и `--profile` — открывает мультивыбор через `inquirers` с пометкой уже установленных рецептов.
   * Поддержка `cfgr apply --profile <name>`.

**DoD:** Проходят все тесты раздела 7 из `TESTS.md`. Все 5 спринтов собраны, `cargo test` и `cargo clippy` зеленые.

---

## Спринт 6: Папка `profiles/`, абстракция `pkg.rs` и батчинг пакетов

**Цель:** Перевести профили в `profiles/*.toml`, добавить управление пакетами на уровне рецептов и профилей, интегрировать проверку `requires.bins` с запланированными пакетами.

### Новые структуры и модуль `pkg.rs`
- `profiles/<name>.toml` → `Profile { extends: Vec<String>, recipes: Vec<String>, packages: Vec<String> }`.
- В `Recipe` добавить поле `packages: Vec<String>` (с `#[serde(default)]`).
- Модуль `pkg.rs`:
  - `pub enum BinCheck { Provided, NotProvided, Unknown }`
  - `pub trait PackageManager`:
    - `fn name(&self) -> &'static str;`
- `fn filter_installed(&self, pkgs: &[String]) -> Result<HashSet<String>>;`
- `fn install(&self, pkgs: &[String]) -> Result<()>;`
- `fn list_explicit(&self) -> Result<HashSet<String>>;`
- `fn check_provides(&self, pkgs: &[String], bin: &str) -> BinCheck;`
- Реализации для Arch (`Paru`, `Yay`, `Pacman` с `sudo` на `install` и `pacman -Fl` для `check_provides`).
- Детектор `detect_package_manager()`: сначала проверяет `CFGR_PKG_MANAGER` (ошибка на `Plan`, если бинарника нет в `$PATH`), иначе автодетект `paru` -> `yay` -> `pacman`.

### Изменения в `planner.rs` и `executor.rs`
- Разворачивание `profiles/<name>.toml` через `extends` (DAG с проверкой циклов).
- Сбор всех `packages` из профиля и выбранных рецептов в единый `HashSet`, фильтрация через `pm.filter_installed()` → `missing_pkgs`.
- Проверка `requires.bins`:
- Если бинарник отсутствует в `$PATH`, но `missing_pkgs` не пуст → вызов `pm.check_provides(&missing_pkgs, bin)`:
- `Provided` → ок.
- `NotProvided` → ошибка на фазе `Plan`.
- `Unknown` → `[WARN]` в плане + добавление `Action::VerifyBins(Vec<String>)` сразу после `Action::InstallPackages`.
- Новые варианты `Action`:
- `Action::InstallPackages(Vec<String>)` — всегда первый в плане.
- `Action::VerifyBins(Vec<String>)` — сразу после установки пакетов, до хуков и симлинков.

**Критерий готовности:** `cfgr apply --profile desktop --dry-run` разворачивает `extends`, показывает единый батч `InstallPackages`, корректно обрабатывает `BinCheck::Unknown` через `VerifyBins` и не падает на свежей системе без базы `pacman -Fy`.

---

## Спринт 7: Refcounting пакетов в `state.toml` и `cfgr doctor`

**Цель:** Безопасный учет установленных `cfgr` пакетов и диагностика «лишних» явно установленных пакетов в системе.

- **Расширение `state.toml`:**
- Хранить привязку `recipe/profile -> packages` и список `managed_packages` с флагом `owned: bool` (`true`, только если пакет был установлен самим `cfgr`, а не присутствовал в системе заранее).
- **Команда `cfgr doctor`:**
- Вызывает `pm.list_explicit()` (`pacman -Qqe`).
- Вычитает объединение всех пакетов из активных профилей и рецептов.
- Выводит список «неучтенных» явно установленных пакетов (кандидаты на добавление в профиль или удаление вручную).
- **Опциональная очистка (`cfgr remove <name> --purge-packages`):**
- Удаляет пакет только если он не используется ни одним другим активным рецептом/профилем в `state.toml` и имеет `owned = true`.

**Критерий готовности:** `cfgr doctor` выводит только неучтенные явно установленные пакеты без шума от транзитивных зависимостей; `state.toml` корректно считает ссылки при пересечении пакетов между двумя рецептами.



---

## Спринт 8: Генератор шаблонов (`cfgr init`), дерево зависимостей (`cfgr tree`) и исключения (`exclude`)

**Цель:** Убрать «магию пустого файла» через генерацию самодокументируемых шаблонов, добавить визуализацию графа профиля и точечное отключение унаследованных рецептов и пакетов.

### Команда `cfgr init [opts]`
- `cfgr init` (в папке конфига): берет имя текущей директории, генерирует `.recipe.toml` с явным `target = "$XDG_CONFIG_HOME/<dir_name>"` и закомментированными примерами для `[links]`, `packages`, `depends_on`, `requires`, `[[prehook]]` / `[[posthook]]`.
- `cfgr init --profile <name>`: создает `profiles/<name>.toml` с шаблоном `extends`, `recipes`, `packages`, `exclude_recipes`, `exclude_packages`.
- Защита от перезаписи: если файл уже существует — ошибка, пока не передан `--force`.
- Обратная совместимость: `Recipe` сохраняет `#[serde(default)]`, старые пустые `.recipe.toml` остаются валидными.

### Исключения (`exclude`)
- Расширение `Profile`: поля `exclude_recipes: Vec<String>` и `exclude_packages: Vec<String>` (с `#[serde(default)]`).
- CLI-флаг в `cfgr apply` и `cfgr tree`: универсальный повторяемый `-x` / `--exclude <name>` (отфильтровывает совпадения и среди рецептов, и среди пакетов).
- Валидация в `planner.rs`: после применения исключений проверяется, не был ли выкинут рецепт или пакет, от которого жестко зависит другой активный рецепт (`depends_on`) — при конфликте ошибка на фазе `Plan` (`Cannot exclude X: required by Y`).
- Если исключенное имя не найдено ни в рецептах, ни в пакетах — `[WARN]` без падения.

### Дерево зависимостей (`cfgr tree`) и подтверждение в `apply`
- Новая команда `cfgr tree <profile> [-x ...]`: read-only валидация графа профиля и печать дерева `extends` -> рецепты -> пакеты.
- Ромбовидные зависимости: повторно встреченный узел не раскрывается заново, а помечается `(*)`.
- Исключенные узлы отображаются в дереве с пометкой `[excluded]`, чтобы был виден эффект фильтрации.
- Интеграция в `cfgr apply`: в интерактивном режиме перед фазой `Execute` выводится итоговое дерево и запрашивается подтверждение (пропускается при `--yes` или `--dry-run`).

**Критерий готовности:** `cfgr init` создает валидный и читаемый `.recipe.toml`; `cfgr tree work -x firefox` показывает дерево с пометкой `[excluded]` для `firefox`, помечает ромбовидные зависимости `(*)` и роняет `Plan` при попытке исключить жесткую зависимость.



---

## Спринт 9: Унификация `[deps]`, удаление `requires.bins` / `VerifyBins` и префиксы (`@`, `cfg:`, `pkg:`, `file:`)

**Цель:** Упростить модель зависимостей в рецептах до одного блока `[deps]`, вычистить устаревшую логику проверки бинарников (`requires.bins`, `BinCheck`, `VerifyBins`) и ввести единую визуальную нотацию для вывода и фильтрации.

### Рефакторинг модели рецепта (`model.rs`)
- Удалить поля `depends_on`, `requires` и корневое `packages` из `Recipe`.
- Ввести единую структуру `Deps` (с `#[serde(default)]`) под секцией `[deps]`:
  - `packages: Vec<String>` — пакеты, устанавливаемые до линковки конфига.
  - `recipes: Vec<String>` — другие рецепты, применяемые раньше текущего (DAG).
  - `files: Vec<String>` — проверка наличия конкретных файлов (раскрытие `env` на фазе `Plan`).
- Обновить шаблон `cfgr init`: генерировать закомментированный блок `[deps]` вместо старых полей.

### Удаление мертвого кода (`pkg.rs`, `planner.rs`, `executor.rs`, тесты)
- Удалить `BinCheck` и метод `PackageManager::check_provides()` (вместе с реализацией `pacman -Fl`).
- Удалить `Action::VerifyBins` из `planner.rs` и его обработчик из `executor.rs`.
- Удалить проверку `requires.bins` и ошибку `MissingBinary` (если бинарник нужен — он добавляется в `[deps].packages`).
- Удалить устаревшие тесты на `requires.bins` и `VerifyBins` (включая **T55–T59**).

### Визуальные префиксы и типизированный `--exclude` (`tree.rs`, `cli.rs`, `planner.rs`)
- Ввести единую нотацию в `cfgr tree` и логах `Plan`:
  - `@<name>` — профиль.
  - `cfg:<name>` — рецепт/конфиг.
  - `pkg:<name>` — системный пакет.
  - `file:<path>` — проверка файла из `[deps].files`.
- Расширить парсинг `-x` / `--exclude`:
  - `-x mako` — исключает и `cfg:mako`, и `pkg:mako` (дефолт).
  - `-x cfg:mako` — исключает только рецепт `mako` (пакет остается).
  - `-x pkg:mako` — исключает только пакет `mako` (рецепт остается).
- Обновить проверку конфликтов исключений: попытка исключить `cfg:<name>` или `pkg:<name>`, на который ссылается активный рецепт в `[deps]`, роняет фазу `Plan`.

**Критерий готовности:** В кодовой базе нет упоминаний `requires.bins`, `BinCheck` и `VerifyBins`; `cfgr tree` рендерит узлы с префиксами `@`, `cfg:`, `pkg:`, `file:`; `-x cfg:mako` и `-x pkg:mako` работают точечно; все тесты проходят.



---

## Спринт 10: Альтернативные источники пакетов (`cargo` и `git`)

**Цель:** Научить `cfgr` устанавливать пакеты не только через системный пакетный менеджер, но и напрямую из Git-репозиториев (через `cargo install --git` для Rust-проектов и клон в кэш + сборку для остальных), сохранив плоскую архитектуру без лишних манифестов.

### Модель данных (`model.rs`)
- Заменить `Vec<String>` в `Profile.packages` и `Recipe.deps.packages` на `Vec<PackageSpec>`.
- Ввести `#[serde(untagged)] pub enum PackageSpec`:
  - `System(String)` — системный пакет (`paru`/`yay`/`pacman`).
  - `Cargo { name: String, cargo: String, bin: Option<String> }` — установка через `cargo install --git <url>` (целевой бинарник по умолчанию равен `name`).
  - `Git { name: String, git: String, build: String, bin: String }` — клон в `$XDG_CACHE_HOME/cfgr/src/<name>` и сборка командой `build`.
- Добавить метод `PackageSpec::name(&self) -> &str` для унификации дедупликации, исключений и вывода.
- Обновить шаблоны `cfgr init`: добавить закомментированные примеры `cargo`- и `git`-пакетов.

### Планировщик (`planner.rs`) и дерево (`tree.rs`)
- Дедупликация по `name`:
  - Одинаковые `PackageSpec` сливаются в один.
  - Конфликтные спецификации с одним `name` (разные URL или провайдеры) → ошибка на фазе `Plan`.
- Идемпотентность для `Cargo` и `Git` на фазе `Plan`: проверка наличия целевого бинарника в `$PATH` (для `Cargo` дополнительно проверяется `$CARGO_HOME/bin` или `~/.cargo/bin`). Если бинарник найден — пакет пропускается и не пересобирается.
- Строгий порядок действий в `Vec<Action>`:
  1. `Action::InstallSystemPackages(Vec<String>)` (чтобы `git`, `rustup` и системные тулчейны успели установиться раньше).
  2. `Action::InstallCargo { name, url, bin }`.
  3. `Action::InstallGit { name, url, build, bin, cache_dir }`.
  4. Хуки, симлинки и копии.
- Поддержка `-x <name>` / `-x pkg:<name>` для `Cargo` и `Git` по полю `name`.
- Обновить `cfgr tree`: рендерить источник в скобках для несистемных пакетов — `pkg:herdr (cargo)`, `pkg:mytool (git)`.

### Исполнитель (`executor.rs`) и `state.toml`
- `InstallCargo`: запускает `cargo install --git <url>` с унаследованными `stdin/stdout/stderr`.
- `InstallGit`: если `$XDG_CACHE_HOME/cfgr/src/<name>` отсутствует — `git clone <url>`, иначе переиспользует директорию; запускает `build` с `cwd` в этой папке и проверяет появление бинарника.
- Расширить запись пакетов в `state.toml` полем `source` (`system` | `cargo` | `git`):
  - `cfgr doctor` сравнивает `pacman -Qqe` только с `system`-пакетами.
  - `cfgr remove --purge-packages` не передает `cargo`/`git`-пакеты в системный пакетный менеджер (выводит `[WARN]`, что пакет установлен не через системный менеджер).

**Критерий готовности:** Профиль со смешанным списком (`"ripgrep"`, `{ name = "herdr", cargo = "..." }`, `{ name = "tool", git = "...", build = "...", bin = "..." }`) корректно строится в `cfgr tree`, ставит системные пакеты до `cargo`/`git`, пропускает уже установленные бинарники при повторном запуске и не ломает `cfgr doctor`.



---

## Спринт 10.1: Инициализация пакетов (`setup`), сохранение порядка и pre-flight проверки провайдеров

**Цель:** Добавить декларативный блок `setup` на системных пакетах (для кейсов вроде `rustup default stable`), гарантировать строгий детерминированный порядок выполнения на всех уровнях и добавить pre-flight валидацию провайдеров `cargo`/`git` на фазе `Plan`.

### Модель данных (`model.rs`)
- Расширить `#[serde(untagged)] pub enum PackageSpec` вариантом для системного пакета с инициализацией:
  - `Cargo { name: String, cargo: String, bin: Option<String> }`
  - `Git { name: String, git: String, build: String, bin: String }`
  - `SystemDetailed { name: String, setup: Vec<String> }`
  - `System(String)`
  - *Важно:* сохранять именно такой порядок вариантов в enum, чтобы `serde` сначала матчил специфичные поля (`cargo`, `git`, `setup`), и только потом простую строку.
- Обновить шаблон `cfgr init --profile`: добавить закомментированный пример `{ name = "rustup", setup = [...] }`.

### Гарантия порядка и дедупликации (`planner.rs`)
- **Запрет на недетерминированный порядок:** при сборе пакетов из профилей и рецептов использовать дедупликацию с сохранением порядка (например, `Vec` + вспомогательный `HashSet` для проверки дубликатов), а не итерацию по `HashSet`.
- **Порядок `RunPackageSetup`:**
  1. Сначала `setup` пакетов из базовых профилей в топологическом порядке `extends` (например, `rust.toml` строго раньше `terminal.toml` и `work.toml`).
  2. Затем `setup` пакетов из рецептов в топологическом порядке `[deps].recipes`.
  3. Внутри одного `setup = [cmd1, cmd2, ...]` команды выполняются строго последовательно; при ненулевом коде возврата выполнение немедленно останавливается.
- **Строгий порядок фаз в `Vec<Action>`:**
  1. `Action::InstallSystemPackages(Vec<String>)` (единый батч).
  2. `Action::RunPackageSetup { name: String, commands: Vec<String> }` (в сохраненном топологическом порядке).
  3. `Action::InstallCargo { ... }` и `Action::InstallGit { ... }`.
  4. Рецепты (`prehook`, симлинки/копии, `posthook`).
- **Идемпотентность `setup`:** в `state.toml` сохранять флаг `setup_done: bool` для пакета; если `setup_done == false` (даже если сам пакет уже был установлен в системе ранее без инициализации) — `RunPackageSetup` добавляется в план.

### Pre-flight проверки провайдеров (`planner.rs`)
- Если в плане есть хотя бы один `Action::InstallCargo`:
  - Проверить работоспособность `cargo` в системе (`cargo --version` возвращает код `0` — это отсекает неинициализированный shim от `rustup`).
  - Если не работает — проверить, что в текущем плане присутствует либо пакет `rust`, либо `rustup` с непустым `setup`.
  - Если нет ни того ни другого — ронять фазу `Plan` с явной ошибкой до любых изменений на диске.
- Если в плане есть хотя бы один `Action::InstallGit`:
  - Проверить наличие `git` в `$PATH` или в `Action::InstallSystemPackages`; иначе ошибка на фазе `Plan`.

### Исключения и `cfgr tree`
- `-x pkg:<name>` (или `-x <name>`) автоматически отменяет и `RunPackageSetup` этого пакета (если при этом ломается pre-flight для `InstallCargo` — `Plan` сразу сообщит об ошибке).
- В `cfgr tree` помечать пакеты с инициализацией суффиксом: `pkg:rustup (+setup)`.

**Критерий готовности:** Профиль `work`, наследующий `rust.toml` (`rustup` + `setup`), в чистой среде без тулчейна строит план строго в порядке `InstallSystemPackages` -> `RunPackageSetup(rustup)` -> `InstallCargo` -> рецепты; забытый `rust.toml` или голый `"rustup"` без `setup` мгновенно ловятся на `--dry-run`.

