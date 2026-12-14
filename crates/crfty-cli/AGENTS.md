# crfty-cli

Starts the coordinator, headless queue and remote worker.

- Keep the CLI dependency tree free of GUI toolkits.
- Use shared engine startup and network worker configuration. Keep signal handling and exit status in this crate.
- Use the engine's typed commands and read model. Leave queue and recovery policy with the engine.
