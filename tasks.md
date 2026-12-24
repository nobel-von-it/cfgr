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

