# План реализации Clone Service (замена ClubFoundry)

## Цель
Локальная служба на TrueNAS (Rust, контейнер), без облака:
- ZVOL-клоны мастера на каждый игровой ПК по расписанию + при изменении мастера;
- iSCSI-цепочка (extent/target/targetextent) + переключение при ребуте;
- очистка старых версий по использованию;
- веб-дашборд + настройки на :3000;
- плоская память (bounded state, очистка, RSS-монитор);
- обновление через GHCR (апдейтер-sidecar);
- миграция конфигурации из clm.db.

## Вне scope (позже, опционально)
- PC-агент со связью к TrueNAS (онлайн через iSCSI-сессии);
- удалённая перезагрузка/локаут; телеметрия игр.

## Архитектура (модули)
1. **config** — загрузка/сохранение/валидация (JSON в томе). Источник истины — файл; API-ключ из env.
2. **truenas** — HTTP-клиент к `/api/v2.0` (trait `TrueNasApi` для моков): `system.info`, `pool.list`, `snapshot.create/list/delete/clone`, `dataset.*`, `iscsi.extent/target/targetextent` CRUD, `sessions`.
3. **engine** — цикл: детект изменения мастера → `snapshot.create` → `target_version` → per-PC `snapshot.clone` → iSCSI-цепочка → switch → cleanup по использованию.
4. **scheduler** — расписание (interval) + триггер по изменению мастера.
5. **web** — дашборд (статус PC×LUN), настройки (interval, pcs, source), `/health`, `/api/config` (GET/POST), `/api/status`.
6. **memory** — RSS-монитор + периодическая очистка старых записей.
7. **updater** — sidecar: проверка GHCR, тянет новый образ, пересоздаёт контейнер, health-гейт, откат.
8. **migration** — импорт из `clm.db` (computers, luns, policy) в config.

## TDD-порядок (тесты → реализация)
- **Stage 1: config.** Тесты: defaults; validate (interval≥1, source не пуст, port≥1); save/load roundtrip; json roundtrip; env overrides. → реализация config.
- **Stage 2: truenas client.** Тесты с mock-сервером: `system.info`, `snapshot.create/clone/list/delete`, iSCSI CRUD, обработка ошибок/ретраев. → реализация клиента.
- **Stage 3: engine.** Тесты с mock `TrueNasApi` (trait): последовательность операций за цикл, switch logic, cleanup по использованию (keep snapshot if any PC uses it). → реализация engine.
- **Stage 4: scheduler.** Тесты: trigger по interval (tokio time pause), trigger по изменению мастера. → реализация.
- **Stage 5: web.** Тесты axum: `/health` 200, `/api/config` GET+POST, `/api/status`, dashboard 200. → реализация роутов + сеттер.
- **Stage 6: memory.** Тест: RSS endpoint; integration: RSS плоский под нагрузкой. → реализация монитора + очистки.
- **Stage 7: updater sidecar.** Тесты: версия check, update, rollback. → реализация.
- **Stage 8: migration.** Тесты: parse `clm.db` → config. → реализация.
- **Stage 9: container + compose + GHCR.** Integration: `docker build`, run, `/health`; sidecar update test. → Dockerfile, compose, sidecar.

## Definition of done
- Каждый модуль: тесты зелёные, clippy чистый.
- Интеграция: служба в контейнере, `/health` отвечает, цикл с mock TrueNAS проходит.
- Память: RSS плоский под нагрузкой.
- README с запуском.

## Текущий статус
- **Stage 0 (скелет): готов** — axum сервер, `/health`, `/api/config`, планировщик-заглушка. Бинарник работает.
- **Stage 1 (config): в работе** — тесты + реализация.