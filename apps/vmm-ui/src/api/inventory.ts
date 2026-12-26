/** Reject broken inventory responses before publishing them to navigation and lists. */
export function inventory<T extends { id: string }>(rows: T[], ...fields: (keyof T)[]): T[] {
  if (!Array.isArray(rows) || rows.some(row => !row || typeof row.id !== 'string' || !row.id ||
    fields.some(field => typeof row[field] !== 'string' || !row[field]))) {
    throw new Error('Invalid inventory response')
  }
  return rows
}
