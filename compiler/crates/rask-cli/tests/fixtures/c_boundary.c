// The C side of c_boundary.rk.
typedef struct { double x, y; } PtD;
typedef struct { float x, y; } PtF;
typedef struct { int x, y; } PtI;

double pt_sum(PtD p) { return (p.x + p.y) * 10; }
float ptf_sum(PtF p) { return (p.x + p.y) * 10; }
int pti_sum(PtI p) { return (p.x + p.y) * 10; }
PtD pt_make(double a, double b) { PtD p = { a, b }; return p; }

double metres(void) { return 21.5; }
double metres_doubled(double m) { return m * 2; }

typedef struct { PtD a; } Wrap;
double wrap_sum(Wrap w) { return (w.a.x + w.a.y) * 10; }
double wrap_of_sum(Wrap w) { return (w.a.x + w.a.y) * 10; }
double pt_sum_m(PtD p) { return (p.x + p.y) * 10; }
