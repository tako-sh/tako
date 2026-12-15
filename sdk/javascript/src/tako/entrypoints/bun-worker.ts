#!/usr/bin/env bun
import { startWorker } from "../worker";

if (import.meta.main) void startWorker();
