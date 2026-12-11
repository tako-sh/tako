/** A build-time discovery result. Calling load evaluates the user module. */
export interface ModuleLoader {
  file: string;
  load: () => Promise<Record<string, unknown>>;
}
