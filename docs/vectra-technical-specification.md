# Vectra --- итоговая техническая спецификация

**Версия:** 1.0\
**Статус:** проектная спецификация для MVP и дальнейшего развития\
**Тип продукта:** высокопроизводительный package и artifact registry\
**Рабочее позиционирование:** *Universal Artifact Infrastructure*\
**Слоган:** *Fast. Reliable. Everywhere.*

> Vectra --- единая платформа для проксирования, кеширования, хранения и
> публикации пакетов из разных экосистем. Проект ориентирован на
> совместимость с существующими клиентами, высокую скорость повторных
> загрузок, эффективное использование ресурсов и простоту эксплуатации.

Название Vectra является рабочим: до публичного запуска необходимо
проверить домены, названия GitHub-организаций и товарные знаки.

------------------------------------------------------------------------

## 1. Цели проекта

Создать более быструю и простую в эксплуатации альтернативу Sonatype
Nexus Repository для хранения и распространения пакетов.

Ключевые цели:

1.  **Performance first** --- низкая задержка и высокая пропускная
    способность, особенно при повторных загрузках.
2.  **Protocol compatibility** --- стандартные клиенты должны работать
    через обычную настройку registry URL.
3.  **Cache-first** --- повторные запросы обслуживаются локальным кешем
    без обращения к upstream.
4.  **Content-addressable storage** --- идентификация объектов по
    SHA-256 и дедупликация.
5.  **Stateless Data Plane** --- возможность горизонтально
    масштабировать узлы.
6.  **Low operational overhead** --- минимум обязательных компонентов и
    простая установка.
7.  **Security by default** --- контроль доступа, проверка целостности и
    аудит.

Vectra не должна быть простым переписыванием Nexus на Rust. Конкурентное
преимущество должно обеспечиваться архитектурой кеширования, быстрым
Data Plane, потоковой передачей данных и минимизацией операций на
критическом пути запроса.

## 2. Область продукта

### 2.1. Типы репозиториев

Поддержать три логических типа:

  Тип      Назначение
  -------- -------------------------------------------------------
  Proxy    Получение пакетов из внешнего registry с кешированием
  Hosted   Хранение и публикация собственных пакетов
  Group    Единая точка доступа к нескольким репозиториям

Пример:

``` text
npm-public
├── npm-internal (hosted)
├── npm-third-party (hosted)
└── npmjs-proxy (proxy)
```

Group repository --- логический routing layer. Он не должен создавать
физические копии файлов.

### 2.2. Приоритеты экосистем

  Экосистема     Приоритет   Основной scope
  -------------- ----------- -----------------------------------------------
  npm            P0          Proxy, Hosted, Group
  PyPI           P0          Proxy, Hosted
  Go Modules     P0          GOPROXY-compatible proxy, private modules
  Cargo          P0          Sparse Registry, download, publish
  Maven          P1          Maven repository layout, Proxy, Hosted, Group
  OCI / Docker   P1          OCI Distribution API, manifests, blobs
  NuGet          P1          NuGet V3
  RubyGems       P2          Proxy, Hosted
  Helm           P2          Repository и OCI
  Raw            P2          Универсальное хранение файлов

Для каждого формата реализуется отдельный протокольный адаптер. Общими
остаются storage, cache, authentication, authorization, observability и
управление репозиториями.

### 2.3. Совместимость

Клиенты должны использовать стандартные инструменты без специальных
плагинов Vectra, если соответствующий протокол этого не требует.

Примеры:

``` bash
npm config set registry https://packages.example.com/npm/
```

``` bash
pip config set global.index-url \
  https://packages.example.com/pypi/simple/
```

Для Go:

``` bash
GOPROXY=https://packages.example.com/go
```

Для Cargo registry пользователь должен иметь возможность настроить
registry стандартными средствами Cargo и использовать совместимый sparse
index.

------------------------------------------------------------------------

## 3. Архитектурные принципы

1.  Разделить Control Plane и Data Plane.
2.  Не выполнять административную логику на критическом пути скачивания.
3.  Не обращаться к PostgreSQL при каждом cache hit.
4.  Не хранить бинарные артефакты в PostgreSQL.
5.  Не делать Redis обязательной зависимостью.
6.  Не использовать глобальные блокировки на репозиторий.
7.  Объединять одновременные запросы одного объекта через
    singleflight/request coalescing.
8.  Не загружать целые файлы в RAM ради хеширования или передачи.
9.  Отделить кеширование metadata от кеширования immutable artifacts.
10. Делать протокольные адаптеры независимыми друг от друга.

## 4. Архитектура системы

### 4.1. Логическая схема

``` text
Clients
 npm / pip / Go / Cargo / Maven / Docker / NuGet
                    |
                    v
             Load Balancer
                    |
                    v
              Vectra Nodes
                    |
          +---------+----------+
          |                    |
          v                    v
      Data Plane          Control Plane
          |                    |
    +-----+------+        Admin UI / API
    |            |             |
    v            v             v
 Protocol     Cache         Config / RBAC
 Adapters     Engine        Repository Mgmt
    |            |
    +------+-----+
           |
           v
      Storage API
           |
      +----+-----+
      |          |
      v          v
   NVMe       S3 / Filesystem
           |
           v
       PostgreSQL
```

Схема логическая: конкретное развертывание может объединять процессы в
одном бинарном файле или разделять узлы в cluster deployment.

### 4.2. Data Plane

Отвечает за:

-   Приём HTTP-запросов.
-   Разбор протокола.
-   Аутентификацию и авторизацию запроса.
-   Маршрутизацию к hosted, proxy и group repositories.
-   Поиск metadata и артефактов.
-   Cache lookup и cache fill.
-   Потоковую передачу файлов.
-   Обращение к upstream.
-   Формирование протокольно-совместимых ответов.

Data Plane должен быть оптимизирован для низкой задержки и высокой
конкурентности.

### 4.3. Control Plane

Отвечает за:

-   Создание и изменение репозиториев.
-   Настройку upstream.
-   Пользователей, роли и permissions.
-   Токены и секреты.
-   Cache policies.
-   Retention policies.
-   Audit log.
-   Административный API.
-   Конфигурацию и health status узлов.

Control Plane не должен быть обязательным синхронным участником каждого
cache hit. Data Plane должен использовать локально загруженную
конфигурацию и продолжать обслуживать допустимые запросы при временной
недоступности Control Plane.

### 4.4. Standalone и Cluster

**Standalone:**

``` text
Client
  |
Vectra binary
  +-- embedded UI
  +-- Data Plane
  +-- Control Plane
  +-- local cache
  +-- filesystem storage
  |
PostgreSQL (optional external service)
```

Для MVP допускается локальный storage и отдельная PostgreSQL. Встроенная
база данных не является обязательной частью первой версии.

**Cluster:**

``` text
             Load Balancer
              /    |    \
           Node1  Node2  Node3
              \    |    /
             Shared Storage
                   |
               PostgreSQL
```

Cluster mode должен использовать shared object storage и внешнюю
PostgreSQL. Локальные RAM/NVMe caches независимы на каждом узле.

------------------------------------------------------------------------

## 5. Технологический стек

  Область            Технология / подход
  ------------------ ------------------------------------
  Основной язык      Rust
  Async runtime      Tokio
  HTTP               Hyper
  Serialization      Serde
  Database           PostgreSQL
  Blob storage       Filesystem / S3-compatible
  Local cache        RAM + NVMe
  Web UI             Server-side templates + HTMX
  Small UI scripts   Vanilla JavaScript
  Metrics            Prometheus
  Logging            `tracing` + `tracing-subscriber`
  Deployment         Docker, Docker Compose; далее Helm
  API                REST / JSON

Rust выбран для предсказуемого управления памятью, асинхронной обработки
большого количества соединений и отсутствия GC pauses.

Конкретные версии библиотек фиксируются в `Cargo.lock`. Перед началом
реализации необходимо проверить актуальные версии и совместимость
выбранных crates.

## 6. Web UI: встроенный интерфейс

Отдельное frontend-приложение не создаётся.

### 6.1. Требования

-   Web UI обслуживается тем же HTTP-сервером.
-   HTML генерируется на стороне сервера.
-   HTMX используется для динамических фрагментов и действий.
-   JavaScript применяется только там, где он действительно нужен.
-   Статические ресурсы встраиваются в Rust binary.
-   В production не требуется Node.js runtime.
-   Отдельный frontend deployment отсутствует.
-   UI можно отключить параметром запуска.
-   Admin UI и Registry API имеют независимые middleware и политики
    доступа.

### 6.2. Маршруты

  Маршрут       Назначение
  ------------- ----------------------
  `/`           Dashboard
  `/admin/*`    Web UI
  `/api/v1/*`   Management API
  `/npm/*`      npm registry
  `/pypi/*`     PyPI registry
  `/go/*`       GOPROXY
  `/cargo/*`    Cargo registry
  `/maven/*`    Maven
  `/v2/*`       OCI Distribution API
  `/health`     Liveness
  `/ready`      Readiness
  `/metrics`    Prometheus metrics

Маршруты конкретных протоколов должны быть настраиваемыми, если это не
нарушает стандартную совместимость клиентов.

### 6.3. Режимы запуска

``` bash
# Полный режим
vectra serve

# Только registry и API
vectra serve --disable-ui
```

### 6.4. Разделы интерфейса

-   Dashboard.
-   Repositories.
-   Packages.
-   Artifact browser.
-   Cache statistics.
-   Upstream configuration.
-   Users & permissions.
-   Audit logs.
-   System status.
-   Storage management.

------------------------------------------------------------------------

## 7. Storage Engine

### 7.1. Content-addressable storage

Каждый бинарный объект идентифицируется криптографическим digest, в MVP
--- SHA-256.

Пример физической структуры:

``` text
storage/
└── sha256/
    ├── a1/
    │   └── b2/
    │       └── a1b2c3d4...
    └── f3/
        └── 91/
            └── f391a...
```

Логическая модель:

``` text
Repository
  └── Package
      └── Version
          └── Artifact
              ├── Digest
              ├── Size
              ├── Content-Type
              └── Storage Reference
```

Одинаковые байтовые объекты должны физически храниться один раз, даже
если на них ссылаются разные repositories или package versions.

### 7.2. Storage abstraction

Предусмотреть общий интерфейс, не привязанный к конкретному протоколу:

``` rust
trait BlobStorage {
    async fn put(
        &self,
        reader: BlobReader,
    ) -> Result<BlobMetadata>;

    async fn get(
        &self,
        digest: Digest,
    ) -> Result<BlobReader>;

    async fn exists(
        &self,
        digest: Digest,
    ) -> Result<bool>;

    async fn delete(
        &self,
        digest: Digest,
    ) -> Result<()>;
}
```

Это концептуальный контракт. Реальная реализация должна учитывать
streaming, cancellation, backpressure, atomic publish и ошибки backend.

### 7.3. Требования к реализации

-   Вычисление SHA-256 во время потоковой загрузки.
-   Отсутствие полного чтения больших файлов в RAM.
-   Временный объект до успешного завершения загрузки.
-   Атомарная публикация объекта.
-   Дедупликация по digest.
-   Учет ссылок на blob.
-   Асинхронная garbage collection.
-   Проверка целостности.
-   Multipart upload для подходящих backend.
-   Поддержка Range requests там, где это допускает backend и протокол.
-   Возможность локального NVMe cache поверх удалённого storage.

Нельзя удалять blob только по отсутствию одной ссылки: garbage
collection должна учитывать транзакции, незавершённые публикации и
временные leases.

### 7.4. Storage backends

Приоритет реализации:

1.  Local filesystem --- P0.
2.  Local NVMe filesystem --- P0, как вариант filesystem backend.
3.  S3-compatible storage --- P1.
4.  Дополнительные object storage backends --- по мере необходимости.

------------------------------------------------------------------------

## 8. Cache Engine

Кеш --- одна из ключевых подсистем Vectra.

### 8.1. Уровни кеша

  -----------------------------------------------------------------------
  Уровень                 Содержимое              Назначение
  ----------------------- ----------------------- -----------------------
  L1 RAM                  Hot metadata,           Минимальная задержка
                          routing/index data, hot 
                          small objects           

  L2 NVMe                 Часто используемые      Быстрый локальный
                          blobs и metadata        storage
                          snapshots               

  L3 Persistent storage   Полный набор объектов   Долговременное хранение
  -----------------------------------------------------------------------

Cache policies должны быть настраиваемыми по repository и типу данных.

### 8.2. Разделение metadata и artifacts

Metadata и бинарные объекты кешируются независимо.

-   Metadata имеет TTL и может требовать revalidation.
-   Immutable artifacts после проверки digest могут храниться бессрочно.
-   Mutable metadata должна учитывать ETag, Last-Modified и протокольные
    правила.
-   Для разных форматов должны быть собственные правила нормализации и
    инвалидации.

### 8.3. Request coalescing

Если много клиентов одновременно запрашивают один отсутствующий объект,
Vectra должна выполнять один upstream download и разделять результат
между ожидающими запросами.

``` text
100 client requests
        |
        v
    Cache Engine
        |
        v
 Singleflight by cache key
        |
        v
  One upstream request
        |
        v
  Shared cached result
        |
        v
  Client responses
```

Отмена одного клиентского запроса не должна автоматически отменять общую
загрузку, если она нужна другим ожидающим клиентам.

### 8.4. Cache key

Ключ должен учитывать как минимум:

``` text
repository_id
protocol
normalized_path
relevant_query_parameters
representation
```

Также необходимо корректно учитывать `Vary`, `Accept-Encoding`,
авторизацию и параметры, влияющие на представление ответа. Нельзя
допускать смешивания приватных и публичных ответов.

### 8.5. Дополнительные механизмы

-   Per-key singleflight.
-   TTL jitter.
-   Stale-while-revalidate там, где безопасно.
-   Stale-if-error там, где допускает протокол и политика.
-   Negative caching с ограниченным TTL.
-   Background refresh.
-   Cache eviction по LRU/TinyLFU или гибридной политике.
-   Ограничение объёма и concurrency.
-   Защита от cache stampede.

Redis не должен быть обязательным для работы локального кеша или
обработки cache hit.

------------------------------------------------------------------------

## 9. Protocol Adapters

Каждый протокольный адаптер использует общие сервисы Vectra, но
реализует семантику конкретной экосистемы.

Общие зависимости адаптера:

-   Repository resolver.
-   Cache Engine.
-   Blob Storage.
-   Authentication / Authorization.
-   Upstream HTTP client.
-   Metrics and logging.
-   Metadata persistence.

Нельзя сводить все форматы к универсальному обработчику URL: протоколы
отличаются metadata, публикацией, индексами, аутентификацией и правилами
целостности.

### 9.1. npm --- P0

Поддержка:

-   Package metadata.
-   Version metadata.
-   Tarball downloads.
-   Scoped packages.
-   Private packages.
-   Publish.
-   Dist-tags.
-   Deprecations.
-   Proxy, Hosted, Group.

Проверить совместимость с актуальным npm Registry API и поведением
популярных клиентов.

### 9.2. PyPI --- P0

Поддержка:

-   PEP 503 Simple Repository API.
-   PEP 691 JSON API.
-   Wheel.
-   Source distributions.
-   Package metadata.
-   Upload.
-   File hashes.
-   Yanking.

Протестировать совместимость с pip и стандартными Python packaging
tools.

### 9.3. Go Modules --- P0

Поддержка:

-   GOPROXY protocol.
-   Module version list.
-   `.info`, `.mod`, `.zip`.
-   Private modules.
-   Module path escaping.
-   Checksum verification.
-   Configurable checksum database policy.

Типовые операции:

``` text
GET /<module>/@v/list
GET /<module>/@v/<version>.info
GET /<module>/@v/<version>.mod
GET /<module>/@v/<version>.zip
```

Отдельно определить стратегию публикации. Стандартный GOPROXY --- прежде
всего протокол чтения, поэтому hosted publishing не следует обещать как
обычную операцию GOPROXY. Для собственного Go module hosting определить
совместимый механизм ingest или отдельный upload API.

Необходимо корректно учитывать `GOSUMDB`, `GONOSUMDB`, `GOPRIVATE` и
связанные настройки клиентов. Vectra не должна незаметно ослаблять
проверку доверия.

### 9.4. Cargo --- P0

Поддержка:

-   Sparse Registry.
-   Registry index.
-   `config.json`.
-   Crate download.
-   Crate publishing.
-   Authentication tokens.
-   Yanking.
-   Index caching.
-   Checksum verification.

Необходимо обеспечить совместимость с Cargo registry configuration и
актуальной спецификацией Cargo registry.

### 9.5. Maven --- P1

-   Maven2 repository layout.
-   POM.
-   JAR и другие artifacts.
-   Metadata XML.
-   SNAPSHOT.
-   Checksums.
-   Releases.
-   Proxy, Hosted, Group.

### 9.6. OCI / Docker --- P1

-   OCI Distribution API.
-   Manifests.
-   Blobs и layers.
-   Tags.
-   Digests.
-   Registry authentication.
-   Range requests.
-   Streaming больших объектов.

OCI следует проектировать с учётом больших blobs и особенностей manifest
negotiation.

### 9.7. NuGet --- P1

-   NuGet V3 service index.
-   Package metadata.
-   Package downloads.
-   Search, если это необходимо для совместимости.
-   Hosted publishing.
-   Proxy и upstream configuration.

### 9.8. P2 форматы

-   RubyGems.
-   Helm.
-   Raw artifacts.

------------------------------------------------------------------------

## 10. Database и модель данных

PostgreSQL хранит metadata, конфигурацию, связи и состояние управления.
Бинарные файлы в PostgreSQL не хранятся.

Основные сущности:

  Сущность             Назначение
  -------------------- -----------------------------------------
  repositories         Конфигурация репозиториев
  upstreams            Внешние registry
  packages             Логические пакеты
  package_versions     Версии
  artifacts            Файлы пакетов
  blobs                Физические объекты
  blob_references      Связи объектов с логическими сущностями
  users                Пользователи
  roles                Роли
  permissions          Разрешения
  access_tokens        Токены
  audit_logs           Аудит
  repository_configs   Версионируемая конфигурация

Пример начальной схемы:

``` sql
CREATE TABLE blobs (
    digest TEXT PRIMARY KEY,
    size BIGINT NOT NULL,
    storage_key TEXT NOT NULL,
    content_type TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE repositories (
    id UUID PRIMARY KEY,
    name TEXT UNIQUE NOT NULL,
    format TEXT NOT NULL,
    type TEXT NOT NULL,
    config JSONB NOT NULL DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE artifacts (
    id UUID PRIMARY KEY,
    repository_id UUID NOT NULL REFERENCES repositories(id),
    package_name TEXT NOT NULL,
    version TEXT,
    filename TEXT NOT NULL,
    digest TEXT NOT NULL REFERENCES blobs(digest),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_artifacts_package
ON artifacts(repository_id, package_name);
```

Это только иллюстративная стартовая схема, не финальная миграция.
Production schema должна включать уникальные ограничения с учетом
семантики каждого формата, индексы, транзакционные правила публикации,
reference management и оптимизацию под реальные запросы.

Не следует хранить все специфичные для протоколов metadata в одной
универсальной JSONB-структуре без индексации. Для часто запрашиваемых
полей нужны нормализованные таблицы или специализированные индексы.

------------------------------------------------------------------------

## 11. API

Базовый префикс Management API:

``` text
/api/v1
```

Основные endpoints:

  Метод    Endpoint                      Назначение
  -------- ----------------------------- ---------------------------------
  GET      `/repositories`               Список репозиториев
  POST     `/repositories`               Создание репозитория
  GET      `/repositories/{id}`          Получение репозитория
  PATCH    `/repositories/{id}`          Изменение конфигурации
  DELETE   `/repositories/{id}`          Удаление
  GET      `/repositories/{id}/health`   Проверка upstream и репозитория
  GET      `/packages`                   Поиск пакетов
  GET      `/cache/stats`                Статистика кеша
  POST     `/cache/clear`                Очистка выбранного кеша
  GET      `/system/health`              Состояние системы
  GET      `/system/metrics`             Системные показатели
  GET      `/users`                      Пользователи
  POST     `/users`                      Создание пользователя

API должен иметь версионирование, стабильные error responses,
pagination, фильтрацию и документацию.

Registry endpoints должны оставаться совместимыми с протоколами
соответствующих package managers и не обязаны следовать форме Management
API.

------------------------------------------------------------------------

## 12. Пример конфигурации

``` yaml
name: npm-public
format: npm
type: proxy

upstream:
  url: https://registry.npmjs.org
  timeout: 10s
  retries: 3

cache:
  metadata_ttl: 300s
  artifact_ttl: immutable
  stale_if_error: true

limits:
  max_connections: 1000
  max_download_size: 2GB

security:
  anonymous_read: true
  allow_publish: false
```

Конфигурация должна валидироваться до применения. Изменения должны иметь
атомарную семантику и распространяться на Data Plane без необходимости
перезапуска, где это возможно.

------------------------------------------------------------------------

## 13. Безопасность

### 13.1. Authentication

-   Anonymous access.
-   Username/password.
-   API tokens.
-   Bearer authentication.
-   Basic authentication для совместимости с package managers.
-   OIDC --- P1/P2.

### 13.2. Authorization

-   RBAC.
-   Repository-level permissions.
-   Read / Write / Delete.
-   Разделение прав на разные форматы.
-   Административные роли.
-   Ограничение доступа к upstream credentials.

### 13.3. Supply chain security

-   SHA-256 verification.
-   Проверка целостности при публикации и скачивании.
-   Immutable releases как опциональная политика.
-   Audit log.
-   Опциональная интеграция SBOM.
-   Опциональное vulnerability scanning.
-   Поддержка signature verification там, где это предусмотрено
    экосистемой.

### 13.4. Защита proxy и сервера

-   SSRF protection.
-   Запрет доступа к localhost, link-local и внутренним IP через
    пользовательский upstream URL.
-   Защита от DNS rebinding.
-   Ограничение размера объектов.
-   Rate limiting.
-   Ограничение количества соединений.
-   Защита от decompression bombs.
-   Изоляция credentials разных upstream.
-   Корректная обработка HTTP redirects.
-   Секреты не должны попадать в логи.

### 13.5. Изоляция приватных данных

Cache key и cache policy должны исключать утечку приватного содержимого
между пользователями и репозиториями. Ответы, зависящие от credentials
или заголовков авторизации, нельзя безусловно помещать в общий публичный
кеш.

------------------------------------------------------------------------

## 14. Performance requirements

Все показатели ниже --- проектные цели для benchmark, а не утверждение о
достигнутой производительности.

  Метрика                                         Начальная целевая величина
  ------------------------------------------- ------------------------------
  Cached metadata P50                                                 ≤ 2 ms
  Cached metadata P95                                                ≤ 10 ms
  Cached metadata P99                                                ≤ 25 ms
  Small artifact P95 до начала передачи                              ≤ 20 ms
  Cache hit ratio на повторяющихся workload                            ≥ 95%
  Базовое потребление памяти Data Plane         Цель ≤ 512 MB без учета кеша
  Availability target                                                 99.95%

Каждый benchmark должен фиксировать: - Hardware. - Storage backend. -
Network latency. - Object size. - Concurrency. - Cache state. -
Количество узлов. - Версии сравниваемых продуктов.

### 14.1. Benchmark suite

Сравнивать Vectra с Nexus Repository и, для npm, с Verdaccio.

Сценарии:

1.  Cold cache.
2.  Warm cache.
3.  Concurrent downloads.
4.  Metadata-heavy workload.
5.  Большие файлы 100 MB--2 GB.
6.  Маленькие файлы 1--100 KB.
7.  Массовый CI workload.
8.  Недоступность upstream.
9.  Перезапуск Data Plane.
10. Работа с удалённым S3-compatible storage.

Главный KPI --- сокращение времени выполнения реального CI pipeline, а
не только максимальный HTTP requests/sec.

### 14.2. Приоритет оптимизаций

1.  Отсутствие SQL на каждом cache hit.
2.  In-memory metadata index.
3.  Streaming и backpressure.
4.  Request coalescing.
5.  Локальный NVMe cache.
6.  HTTP keep-alive и connection pooling.
7.  Минимизация лишней сериализации.
8.  Асинхронный upstream.
9.  Background metadata refresh.
10. Отдельные resource pools для metadata и больших файлов.

------------------------------------------------------------------------

## 15. Observability

OpenTelemetry откладывается и не входит в MVP.

В первой версии реализовать:

-   Prometheus `/metrics`.
-   Structured JSON logging.
-   Request ID.
-   HTTP latency histograms.
-   Cache hit/miss counters.
-   Upstream latency и error counters.
-   Storage operation metrics.
-   Active connections.
-   Health и readiness endpoints.

Основные Dashboard metrics:

-   Requests/sec.
-   Cache hit ratio.
-   Upstream traffic.
-   Download throughput.
-   P50 / P95 / P99 latency.
-   Storage utilization.
-   Number of packages and artifacts.
-   Active connections.
-   Upstream errors.

Модуль observability не должен зависеть от OpenTelemetry. В будущем OTel
можно добавить как дополнительный exporter/instrumentation layer без
изменения основных контрактов Data Plane.

------------------------------------------------------------------------

## 16. Масштабирование и отказоустойчивость

Требования:

-   Stateless Data Plane.
-   Горизонтальное масштабирование.
-   Shared object storage в cluster mode.
-   Внешняя PostgreSQL.
-   Независимые локальные кеши узлов.
-   Версионирование конфигурации.
-   Graceful shutdown.
-   Readiness/liveness probes.
-   Rolling upgrades.
-   Backup и restore.
-   Проверка восстановления после аварийного завершения.
-   Продолжение обслуживания допустимых cache hits при временной
    недоступности Control Plane.

Для MVP достаточно standalone deployment. Cluster mode и multi-region
--- последующие этапы.

------------------------------------------------------------------------

## 17. Deployment

### 17.1. Приоритеты

  Способ установки      Приоритет
  --------------------- -----------
  Docker                P0
  Docker Compose        P0
  Linux binary          P1
  Helm Chart            P1
  Kubernetes Operator   P2

### 17.2. Пример Docker Compose

``` yaml
services:
  vectra:
    image: vectra:latest
    ports:
      - "8080:8080"
      - "9090:9090"
    volumes:
      - ./data:/data
    environment:
      DATABASE_URL: postgres://vectra:secret@postgres/vectra
      STORAGE_PATH: /data/blobs
    depends_on:
      - postgres

  postgres:
    image: postgres:17
    environment:
      POSTGRES_DB: vectra
      POSTGRES_USER: vectra
      POSTGRES_PASSWORD: secret
    volumes:
      - postgres_data:/var/lib/postgresql/data

volumes:
  postgres_data:
```

Это пример для локального запуска. Production deployment должен
использовать секреты вне compose-файла, TLS, backup PostgreSQL и
storage, health checks и закрепленные версии образов.

------------------------------------------------------------------------

## 18. Структура monorepo

``` text
vectra/
├── crates/
│   ├── server/
│   ├── core/
│   ├── data-plane/
│   ├── control-plane/
│   ├── repository/
│   ├── storage/
│   ├── cache/
│   ├── database/
│   ├── auth/
│   ├── admin-ui/
│   ├── observability/
│   ├── upstream/
│   ├── workers/
│   └── protocols/
│       ├── npm/
│       ├── pypi/
│       ├── golang/
│       ├── cargo/
│       ├── maven/
│       ├── oci/
│       ├── nuget/
│       ├── rubygems/
│       └── helm/
│
├── web/
│   ├── templates/
│   └── static/
│       ├── css/
│       ├── js/
│       └── images/
│
├── migrations/
├── deployments/
│   ├── docker/
│   ├── compose/
│   └── helm/
├── benchmarks/
├── integration-tests/
│   ├── npm/
│   ├── pypi/
│   ├── golang/
│   └── cargo/
├── docs/
├── Cargo.toml
└── README.md
```

Структура предварительная. Необходимо избегать чрезмерного дробления
crates до появления реальных границ ответственности. Протокольные
адаптеры должны иметь четкие интерфейсы и тестироваться независимо.

------------------------------------------------------------------------

## 19. План разработки

### Phase 1 --- Core Infrastructure

-   Rust HTTP server.
-   Request router.
-   Repository abstraction.
-   Storage Engine.
-   Cache Engine.
-   PostgreSQL integration.
-   In-memory metadata index.
-   Authentication foundation.
-   Embedded Admin UI.
-   Prometheus metrics.
-   Structured logging.
-   Docker Compose.

**Результат:** работающее ядро с тестируемыми storage и cache
abstractions.

### Phase 2 --- Initial Ecosystems

Все четыре формата имеют приоритет P0:

-   npm Proxy / Hosted / Group.
-   PyPI Proxy / Hosted.
-   Go GOPROXY-compatible proxy.
-   Cargo Sparse Registry.
-   Cargo publishing.
-   Протокольные integration tests.

**Результат:** полезный registry для основных экосистем JavaScript,
Python и Rust/Go.

### Phase 3 --- Performance & Reliability

-   Singleflight.
-   NVMe cache tuning.
-   Streaming optimization.
-   Memory profiling.
-   Cache stampede protection.
-   Load testing.
-   Crash recovery tests.
-   Benchmark against Nexus and Verdaccio.

**Результат:** измеримое преимущество на целевых workload.

### Phase 4 --- Management & Production Hardening

-   Полноценный Admin UI.
-   Repository management.
-   RBAC.
-   Audit logs.
-   Upstream configuration.
-   Backup/restore.
-   Retention и garbage collection.
-   Документация и миграции.

### Phase 5 --- Additional Ecosystems

-   Maven.
-   OCI / Docker.
-   NuGet.

### Phase 6 --- Enterprise

-   Cluster mode.
-   S3-compatible storage.
-   Replication.
-   OIDC.
-   Security scanning.
-   OpenTelemetry.
-   Kubernetes Operator.
-   Nexus migration tooling.
-   Multi-region/edge caching.

------------------------------------------------------------------------

## 20. Критерии готовности MVP

MVP считается готовым, если:

-   [ ] npm install работает через Vectra.
-   [ ] npm publish работает для Hosted repository.
-   [ ] pip install работает через Vectra.
-   [ ] Python package upload работает.
-   [ ] Go clients могут использовать Vectra как GOPROXY.
-   [ ] Cargo clients могут использовать Vectra Sparse Registry.
-   [ ] Cargo publishing работает.
-   [ ] Proxy кеширует metadata и бинарные объекты.
-   [ ] Повторное скачивание не обращается к upstream при cache hit.
-   [ ] Одновременные запросы одного объекта объединяются.
-   [ ] Проверяется целостность объектов.
-   [ ] Поддерживаются private repositories.
-   [ ] Реализованы Hosted и Proxy; Group --- для форматов, где он
    определен и корректен.
-   [ ] Сервис восстанавливается после перезапуска.
-   [ ] Незавершенная публикация не приводит к появлению частичного
    доступного объекта.
-   [ ] Есть интеграционные тесты для стандартных клиентов.
-   [ ] Есть benchmark suite.
-   [ ] Есть документация по установке и настройке.

------------------------------------------------------------------------

## 21. Nexus migration

Предусмотреть миграционный инструментарий:

-   Импорт repository configuration через API или экспорт.
-   Перенос пользователей и permissions там, где это возможно безопасно.
-   Экспорт и импорт артефактов.
-   Проверка digest после миграции.
-   Dry-run режим.
-   Отчет о пропущенных или несовместимых объектах.
-   Возможность миграции без прямого доступа к внутренней структуре
    Nexus storage.

Нельзя предполагать, что внутренний формат хранения Nexus является
стабильным публичным API.

------------------------------------------------------------------------

## 22. Ключевые архитектурные решения

  Решение                         Выбранный подход
  ------------------------------- ---------------------------------
  Основной язык                   Rust
  Frontend                        Встроенный SSR + HTMX
  Отдельное frontend приложение   Нет
  Production Node.js runtime      Не требуется
  Deployment MVP                  Один Vectra binary + PostgreSQL
  Control Plane / Data Plane      Логически разделены
  Storage                         Content-addressable blobs
  Database                        PostgreSQL для metadata
  Cache                           RAM + NVMe + persistent storage
  Redis                           Необязателен
  OpenTelemetry                   Отложен
  MVP форматы                     npm, PyPI, Go, Cargo
  Следующие форматы               Maven, OCI, NuGet

## 23. Итоговое позиционирование

**Vectra --- Universal Artifact Infrastructure.**

Высокопроизводительная платформа для package registries и artifact
storage, которая объединяет:

-   npm.
-   PyPI.
-   Go Modules.
-   Cargo.
-   Maven.
-   Docker / OCI.
-   NuGet.
-   Другие форматы в дальнейшем.

Ключевое отличие --- единый быстрый Data Plane, общие Storage и Cache
Engines, встроенный интерфейс и минимальная операционная сложность.

### Главный принцип разработки

Сначала построить надежное и быстрое ядро, затем реализовать четыре
приоритетных протокола --- npm, PyPI, Go и Cargo --- и доказать
производительность benchmark-тестами. Не начинать с enterprise-функций,
отдельного frontend-приложения или преждевременной микросервисной
архитектуры.

------------------------------------------------------------------------

## 24. Полезные первичные спецификации

-   Sonatype Repository Types:
    https://help.sonatype.com/en/repository-types.html
-   Sonatype Storage Guide:
    https://help.sonatype.com/en/storage-guide.html
-   Python PEP 503: https://peps.python.org/pep-0503/
-   Python PEP 691: https://peps.python.org/pep-0691/
-   npm Registry API:
    https://github.com/npm/registry/blob/master/docs/REGISTRY-API.md
-   Go Modules Reference: https://go.dev/ref/mod
-   Go GOPROXY protocol: https://go.dev/ref/mod#protocol
-   Cargo Registry documentation:
    https://doc.rust-lang.org/cargo/reference/registries.html
-   Cargo Registry index:
    https://doc.rust-lang.org/cargo/reference/registry-index.html
-   OCI Distribution Specification:
    https://github.com/opencontainers/distribution-spec
-   NuGet V3 API: https://learn.microsoft.com/nuget/api/overview
