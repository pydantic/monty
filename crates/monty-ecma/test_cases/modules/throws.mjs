// a module whose body throws
export const before = 1;
throw new RangeError('module failed');
