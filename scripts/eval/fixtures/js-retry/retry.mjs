export async function retryAsync(fn, maxAttempts = 3) {
  if (maxAttempts < 1) {
    throw new Error("maxAttempts must be >= 1");
  }
  let lastError;
  // BUG: off-by-one loop runs maxAttempts - 1 times and swallows lastError on failure
  for (let attempt = 1; attempt < maxAttempts; attempt++) {
    try {
      return await fn(attempt);
    } catch (err) {
      lastError = err;
    }
  }
  return undefined;
}
