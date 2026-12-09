#!/usr/bin/env bun
import { startBunWorker } from "../bun-worker";

if (import.meta.main) void startBunWorker();
