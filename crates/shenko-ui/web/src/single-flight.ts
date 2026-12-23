/** Runs one load at a time. Calls made during a load share one run that starts after it. */
export function singleFlight<T>(load: () => Promise<T>): () => Promise<T> {
  let running: Promise<T> | undefined;
  let next: Promise<T> | undefined;
  const start = (): Promise<T> => {
    next = undefined;
    const run = load();
    const done = () => { if (running === run) running = undefined; };
    running = run;
    run.then(done, done);
    return run;
  };
  return () => next ?? (running ? next = running.then(start, start) : start());
}
