.PHONY: help build release run check test test-verbose fmt fmt-check clippy lint clean backup docker-build docker-up docker-down docker-logs docker-ps

CARGO ?= cargo
HOST ?= 127.0.0.1
PORT ?= 8080
DATABASE_PATH ?= ./data/vectra.db
STORAGE_PATH ?= ./data/blobs
BACKUP_PATH ?= ./data/backups
RUST_LOG ?= info
COMPOSE ?= docker compose
COMPOSE_FILE ?= deployments/compose/docker-compose.yml

# Bypass proxies for local test traffic (project convention).
TEST_ENV = NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost

help: ## Show available commands
	@awk 'BEGIN {FS = ":.*##"; printf "Usage: make <target>\n\nTargets:\n"} /^[a-zA-Z0-9_.-]+:.*##/ {printf "  %-16s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

build: ## Build debug binary
	$(CARGO) build

release: ## Build optimized release binary
	$(CARGO) build --release

run: ## Run locally (HOST=$(HOST) PORT=$(PORT))
	mkdir -p ./data
	VECTRA_HOST=$(HOST) VECTRA_PORT=$(PORT) \
	VECTRA_DATABASE_PATH=$(DATABASE_PATH) VECTRA_STORAGE_PATH=$(STORAGE_PATH) \
	VECTRA_BACKUP_PATH=$(BACKUP_PATH) RUST_LOG=$(RUST_LOG) \
	$(CARGO) run

check: ## Type-check the workspace
	$(CARGO) check --all-targets

test: ## Run tests (with NO_PROXY for localhost)
	$(TEST_ENV) $(CARGO) test

test-verbose: ## Run tests with output (nocapture)
	$(TEST_ENV) $(CARGO) test -- --nocapture

fmt: ## Format code
	$(CARGO) fmt --all

fmt-check: ## Check formatting (not a project gate)
	$(CARGO) fmt --all -- --check

clippy: ## Run clippy lints
	$(CARGO) clippy --all-targets

lint: check clippy ## Run check and clippy (fmt-check is separate; codebase is not rustfmt-normalized)

clean: ## Remove build artifacts
	$(CARGO) clean

backup: ## Create a database backup snapshot (optional DIR=./data/backups)
	mkdir -p ./data
	VECTRA_DATABASE_PATH=$(DATABASE_PATH) VECTRA_STORAGE_PATH=$(STORAGE_PATH) \
	VECTRA_BACKUP_PATH=$(BACKUP_PATH) \
	$(CARGO) run -- backup $(DIR)

docker-build: ## Build the Docker image via compose
	$(COMPOSE) -f $(COMPOSE_FILE) build

docker-up: ## Start the service with Docker Compose
	$(COMPOSE) -f $(COMPOSE_FILE) up -d

docker-down: ## Stop Docker Compose service
	$(COMPOSE) -f $(COMPOSE_FILE) down

docker-logs: ## Follow Docker Compose logs
	$(COMPOSE) -f $(COMPOSE_FILE) logs -f

docker-ps: ## Show Docker Compose service status
	$(COMPOSE) -f $(COMPOSE_FILE) ps
