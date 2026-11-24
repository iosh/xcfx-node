export class CliUsageError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "CliUsageError";
  }
}

class CleanupError extends AggregateError {
  constructor(primary: unknown, cleanup: unknown) {
    super(
      [primary, cleanup],
      `${errorMessage(primary)}; cleanup also failed: ${errorMessage(cleanup)}`,
      { cause: primary },
    );
  }
}

export function withCleanupError(primary: unknown, cleanup: unknown): Error {
  return new CleanupError(primary, cleanup);
}

const NATIVE_TYPE_ERROR_CODES = new Set([
  "InvalidArg",
  "ObjectExpected",
  "ArrayExpected",
  "StringExpected",
  "NumberExpected",
  "BooleanExpected",
]);

function isNativeTypeError(error: Error): boolean {
  return (
    "code" in error &&
    typeof error.code === "string" &&
    NATIVE_TYPE_ERROR_CODES.has(error.code)
  );
}

export function exitCode(error: unknown): number {
  if (error instanceof CleanupError) return exitCode(error.cause);
  if (error instanceof CliUsageError) return 2;
  if (
    error instanceof Error &&
    (isNativeTypeError(error) ||
      ("code" in error && error.code === "INVALID_CONFIG"))
  ) {
    return 2;
  }
  return 1;
}

export function errorMessage(error: unknown): string {
  if (!(error instanceof Error)) return "Node command failed.";
  return isNativeTypeError(error)
    ? "Invalid node or listener configuration. Check field types and values."
    : error.message;
}
