import { useEffect, useRef, useState } from 'react';

interface KeyGateProps {
  onSubmit: (key: string) => Promise<boolean>;
  error?: string;
}

/**
 * First-run / session-expired credential gate.
 *
 * The control-plane serves the app shell without authentication (so the GUI can
 * render) but requires a bearer key for /api/* and /v1/*. When the first
 * authenticated request returns 401 and no key is set, show this instead of an
 * empty shell with generic "Backend unreachable" errors.
 *
 * The key is kept in memory by the API client (never localStorage), consistent
 * with the rest of the app's credential handling.
 */
export function KeyGate({ onSubmit, error = '' }: KeyGateProps) {
  const [value, setValue] = useState('');
  const [show, setShow] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [localError, setLocalError] = useState('');
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const key = value.trim();
    if (!key) {
      setLocalError('Enter the API key.');
      return;
    }
    setSubmitting(true);
    setLocalError('');
    try {
      const ok = await onSubmit(key);
      if (!ok) {
        setLocalError('That key was not accepted. Check the API key and try again.');
      }
    } catch {
      setLocalError('Could not reach the API. Check your connection and try again.');
    } finally {
      setSubmitting(false);
    }
  };

  const message = localError || error;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/95 p-4"
      role="dialog"
      aria-modal="true"
      aria-labelledby="api-key-gate-title"
    >
      <div className="w-full max-w-md rounded-2xl border border-slate-800 bg-slate-900 p-6 shadow-2xl">
        <h1 id="api-key-gate-title" className="text-xl font-bold text-white">
          API key required
        </h1>
        <p className="mt-2 text-sm text-slate-400">
          Ghostlink Studio needs a bearer key to reach the control plane. Enter the key printed by the
          launcher (or the current API key) to connect.
        </p>

        <form onSubmit={handleSubmit} className="mt-4 space-y-3">
          <label htmlFor="api-key-input" className="block text-xs font-medium uppercase tracking-wide text-slate-500">
            API key
          </label>
          <div className="flex gap-2">
            <input
              id="api-key-input"
              type={show ? 'text' : 'password'}
              value={value}
              onChange={(e) => setValue(e.target.value)}
              autoComplete="off"
              ref={inputRef}
              aria-label="API key"
              aria-invalid={Boolean(message)}
              aria-describedby="api-key-gate-error"
              className="min-w-0 flex-1 rounded-lg border border-slate-700 bg-slate-950 px-3 py-2 text-sm text-white placeholder:text-slate-600 focus:border-blue-500 focus:outline-none focus:ring-2 focus:ring-blue-500/40"
              placeholder="Paste API key"
            />
            <button
              type="button"
              onClick={() => setShow((v) => !v)}
              className="rounded-lg border border-slate-700 px-3 text-sm text-slate-400 hover:text-white focus-visible:ring-2 focus-visible:ring-blue-500 focus-visible:outline-none"
              aria-label={show ? 'Hide API key' : 'Show API key'}
            >
              {show ? 'Hide' : 'Show'}
            </button>
          </div>

          <div id="api-key-gate-error" aria-live="polite">
            {message && <p role="alert" className="text-sm text-red-400">{message}</p>}
          </div>

          <button
            type="submit"
            disabled={submitting}
            className="w-full rounded-lg bg-blue-600 px-4 py-2 text-sm font-semibold text-white hover:bg-blue-500 focus-visible:ring-2 focus-visible:ring-blue-400 focus-visible:outline-none disabled:opacity-50"
          >
            {submitting ? 'Connecting…' : 'Connect'}
          </button>
        </form>
      </div>
    </div>
  );
}

export default KeyGate;