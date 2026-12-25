# Kora Web App

This package (`apps/web`) is the **main dashboard** for the Kora Protocol web application.

> Looking for the treasury view? See [`apps/web/treasury/README.md`](./treasury/README.md).

## Running locally

From the `apps/web` directory:

```bash
# Install dependencies
npm install

# Build the package
npm run build

# Run tests
npm test
```

Available scripts (from `apps/web/package.json`):

- `npm run build` — compile TypeScript with `tsc`
- `npm test` — run the Jest test suite
- `npm run test:coverage` — run Jest with coverage
