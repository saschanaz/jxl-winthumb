use jxl::api::{JxlParallelRunner, JxlParallelRunnerFun};
use rayon::iter::{IntoParallelIterator, ParallelIterator};

// Copypaste of what jxl_cli has:
// https://github.com/libjxl/jxl-rs/blob/dcefbcf7021e79f3efabc5d91cbd26077e5ed02c/jxl_cli/src/dec/mod.rs#L46-L56
pub struct RayonParallelRunner;

impl JxlParallelRunner for RayonParallelRunner {
    fn run(&mut self, num: usize, fun: &JxlParallelRunnerFun) -> jxl::error::Result<()> {
        (0..num).into_par_iter().try_for_each(fun)
    }

    fn num_threads(&self) -> usize {
        rayon::current_num_threads()
    }
}
